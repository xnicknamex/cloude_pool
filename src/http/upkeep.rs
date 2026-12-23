//! Health, incidents, the audit log, upkeep settings, and the pages that let
//! an account leave (M6-7, ADR 0014 section 8). Only an owner session reaches
//! these routes. The pages inform and offer; draining, declaring an account
//! lost, and deleting after a restore each need the owner's confirmation.

use std::sync::atomic::Ordering;

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::accounts::{message, nudge, see_host};
use super::guard::OwnerSession;
use super::html::render;
use super::mirrors::{refused, services};
use super::{AppState, internal_error, see_other};
use crate::audit::AuditEntry;
use crate::clock::utc_text;
use crate::hosts::{Account, AccountHealth, AccountId, Lifecycle};
use crate::mirrors::{
    ALERT_HOURS, AccountFigures, DrainPreview, Incident, Leaving, LossPreview, PoolFigures,
    PreviewToken,
};
use crate::storage::pool::{GRACE_DAYS, SCRUB_DAYS};

/// Ended incidents shown.
const ENDED_SHOWN: u32 = 50;
/// Audit entries per page.
const AUDIT_PAGE: u32 = 100;
/// Versions a loss preview names.
const LOST_SHOWN: usize = 20;

fn time(at_ms: Option<i64>) -> String {
    at_ms.map(utc_text).unwrap_or_default()
}

struct IncidentRow {
    scope: String,
    host_href: String,
    problem: String,
    first: String,
    since: String,
    occurrences: u64,
    last: String,
    next: String,
    ended: String,
    alerted: bool,
    /// The repair preview a long outage offers.
    repair_href: String,
    /// For a single account: the preview of declaring it lost.
    lost_href: Option<String>,
}

fn incident_row(i: Incident) -> IncidentRow {
    let host = i.host.get();
    IncidentRow {
        lost_href: i
            .account
            .as_ref()
            .map(|(id, _)| format!("/admin/accounts/{}/lost", id.get())),
        scope: match i.account {
            Some((_, label)) => format!("{} / {label}", i.host_label),
            None => format!("{} (whole host)", i.host_label),
        },
        host_href: format!("/admin/hosts/{host}"),
        problem: i.problem,
        first: utc_text(i.first_at_ms),
        since: utc_text(i.since_ms),
        occurrences: i.occurrences,
        last: utc_text(i.last_at_ms),
        next: time(i.next_try_at_ms),
        ended: time(i.ended_at_ms),
        alerted: i.alerted,
        repair_href: format!("/admin/mirrors/repair?path=%2F&host={host}"),
    }
}

struct HealthRow {
    host: String,
    host_href: String,
    account: String,
    lifecycle: &'static str,
    state: String,
    problem: bool,
    failures: u32,
    last_ok: String,
    last_failure: String,
    next: String,
}

#[derive(Template)]
#[template(path = "status.html")]
struct StatusPage {
    title: &'static str,
    csrf: String,
    open: Vec<IncidentRow>,
    ended: Vec<IncidentRow>,
    accounts: Vec<HealthRow>,
    alert_hours: u32,
}

/// `GET /admin/status`: what is out now, what was, and every account.
pub(super) async fn status(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    let (dav, mirrors) = match services(&state) {
        Ok(services) => services,
        Err(response) => return response,
    };
    let (incidents, alert_hours) =
        match tokio::try_join!(mirrors.incidents(ENDED_SHOWN), mirrors.alert_hours()) {
            Ok(found) => found,
            Err(e) => return internal_error("status page", &e),
        };
    let (ended, open): (Vec<_>, Vec<_>) =
        incidents.into_iter().partition(|i| i.ended_at_ms.is_some());
    let backends = dav.pool().backends();
    let health = backends.health();
    let unavailable = backends.unavailable();
    let registry = state.accounts.registry();
    let hosts = match registry.hosts().await {
        Ok(hosts) => hosts,
        Err(e) => return internal_error("status page", &e),
    };
    let mut accounts = Vec::new();
    for host in hosts {
        let all = match registry.accounts(host.id).await {
            Ok(all) => all,
            Err(e) => return internal_error("status page", &e),
        };
        for account in all {
            let known = health.as_ref().and_then(|h| h.status(account.id));
            let (text, problem) = match (&known, unavailable.get(&account.id)) {
                (_, Some(reason)) => (format!("not opened: {reason}"), true),
                (Some(h), None) => state_text(h),
                (None, None) => ("not opened".to_owned(), false),
            };
            let h = known.unwrap_or_default();
            accounts.push(HealthRow {
                host: host.label.clone(),
                host_href: format!("/admin/hosts/{}", host.id.get()),
                account: account.label,
                lifecycle: account.lifecycle.as_str(),
                state: text,
                problem,
                failures: h.failures,
                last_ok: time(h.last_ok_at_ms),
                last_failure: time(h.last_failure_at_ms),
                next: time(h.next_probe_at_ms),
            });
        }
    }
    render(
        StatusCode::OK,
        &StatusPage {
            title: "Health and incidents",
            csrf: session.token.csrf_token().to_string(),
            open: open.into_iter().map(incident_row).collect(),
            ended: ended.into_iter().map(incident_row).collect(),
            accounts,
            alert_hours,
        },
    )
}

fn state_text(h: &AccountHealth) -> (String, bool) {
    match (h.problem(), h.full) {
        (Some(problem), true) => (format!("{problem}; full"), true),
        (Some(problem), false) => (problem, true),
        (None, true) => ("full: no new data".to_owned(), true),
        (None, false) => ("ok".to_owned(), false),
    }
}

#[derive(Template)]
#[template(path = "metrics.html")]
struct MetricsPage {
    title: &'static str,
    csrf: String,
    version: &'static str,
    uptime: String,
    requests: u64,
    server_errors: u64,
    pool: PoolFigures,
    jobs: Vec<(&'static str, u64)>,
    /// Host and account by name.
    accounts: Vec<(String, String, AccountFigures)>,
}

/// `GET /admin/metrics`: figures of this run and of the pool.
pub(super) async fn metrics(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    let (_, mirrors) = match services(&state) {
        Ok(services) => services,
        Err(response) => return response,
    };
    let (pool, jobs) = match tokio::try_join!(mirrors.figures(), mirrors.job_counts()) {
        Ok(found) => found,
        Err(e) => return internal_error("metrics page", &e),
    };
    let registry = state.accounts.registry();
    let mut accounts = Vec::new();
    let hosts = match registry.hosts().await {
        Ok(hosts) => hosts,
        Err(e) => return internal_error("metrics page", &e),
    };
    for host in hosts {
        let all = match registry.accounts(host.id).await {
            Ok(all) => all,
            Err(e) => return internal_error("metrics page", &e),
        };
        for account in all {
            if let Some(&f) = pool.accounts.iter().find(|f| f.account == account.id) {
                accounts.push((host.label.clone(), account.label, f));
            }
        }
    }
    let minutes = state.traffic.started.elapsed().as_secs() / 60;
    render(
        StatusCode::OK,
        &MetricsPage {
            title: "Metrics",
            csrf: session.token.csrf_token().to_string(),
            version: env!("CARGO_PKG_VERSION"),
            uptime: format!(
                "{} days {} hours {} minutes",
                minutes / 1440,
                minutes / 60 % 24,
                minutes % 60
            ),
            requests: state.traffic.requests.load(Ordering::Relaxed),
            server_errors: state.traffic.server_errors.load(Ordering::Relaxed),
            jobs: jobs.into_iter().map(|(s, n)| (s.as_str(), n)).collect(),
            pool,
            accounts,
        },
    )
}

#[derive(serde::Deserialize)]
pub(super) struct AuditQuery {
    before: Option<i64>,
}

struct AuditRow {
    at: String,
    entry: AuditEntry,
}

#[derive(Template)]
#[template(path = "audit.html")]
struct AuditPage {
    title: &'static str,
    csrf: String,
    entries: Vec<AuditRow>,
    next: Option<i64>,
}

/// `GET /admin/audit`: what was changed, the newest first.
pub(super) async fn audit(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(query): Form<AuditQuery>,
) -> Response {
    let log = state.accounts.audit();
    let mut entries = match log.entries(query.before, AUDIT_PAGE + 1).await {
        Ok(entries) => entries,
        Err(e) => return internal_error("audit log", &e),
    };
    let more = entries.len() > AUDIT_PAGE as usize;
    entries.truncate(AUDIT_PAGE as usize);
    let next = entries.last().filter(|_| more).map(|e| e.id);
    render(
        StatusCode::OK,
        &AuditPage {
            title: "Audit log",
            csrf: session.token.csrf_token().to_string(),
            entries: entries
                .into_iter()
                .map(|entry| AuditRow {
                    at: utc_text(entry.at_ms),
                    entry,
                })
                .collect(),
            next,
        },
    )
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    title: &'static str,
    csrf: String,
    scrub_days: u32,
    grace_days: u32,
    alert_hours: u32,
    /// Deletions wait since a backup was restored.
    held: bool,
}

/// `GET /admin/settings`.
pub(super) async fn settings(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let (scrub_days, grace_days, alert_hours, held) = match tokio::try_join!(
        mirrors.scrub_days(),
        mirrors.grace_days(),
        mirrors.alert_hours(),
        mirrors.reclamation_held()
    ) {
        Ok(found) => found,
        Err(e) => return internal_error("settings page", &e),
    };
    render(
        StatusCode::OK,
        &SettingsPage {
            title: "Settings",
            csrf: session.token.csrf_token().to_string(),
            scrub_days,
            grace_days,
            alert_hours,
            held,
        },
    )
}

#[derive(serde::Deserialize)]
pub(super) struct SettingsForm {
    scrub_days: String,
    grace_days: String,
    alert_hours: String,
}

/// `POST /admin/settings`. All values are checked before any is stored.
pub(super) async fn save_settings(
    State(state): State<AppState>,
    Form(form): Form<SettingsForm>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let number = |text: &str, range: std::ops::RangeInclusive<u32>| {
        text.trim().parse().ok().filter(|n| range.contains(n))
    };
    let (Some(scrub), Some(grace), Some(alert)) = (
        number(&form.scrub_days, SCRUB_DAYS),
        number(&form.grace_days, GRACE_DAYS),
        number(&form.alert_hours, ALERT_HOURS),
    ) else {
        let text = format!(
            "Days must be whole numbers from {} to {}, hours from {} to {}.",
            GRACE_DAYS.start(),
            GRACE_DAYS.end(),
            ALERT_HOURS.start(),
            ALERT_HOURS.end()
        );
        return message(StatusCode::BAD_REQUEST, "Not changed", &text);
    };
    let saved = async {
        mirrors.set_scrub_days(scrub).await?;
        mirrors.set_grace_days(grace).await?;
        mirrors.set_alert_hours(alert).await
    };
    match saved.await {
        Ok(()) => see_other("/admin/settings"),
        Err(e) => refused(e),
    }
}

/// `POST /admin/settings/allow-deletions`: the owner's word after a restore.
pub(super) async fn allow_deletions(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let actor = session.grant.actor(Vec::new());
    match mirrors.allow_reclamation(&actor).await {
        Ok(()) => see_other("/admin/settings"),
        Err(e) => refused(e),
    }
}

/// 303 to the page that says how far the account's leaving is.
fn see_drain(id: i64) -> Response {
    match HeaderValue::try_from(format!("/admin/accounts/{id}/drain")) {
        Ok(location) => (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response(),
        Err(e) => internal_error("drain redirect", &e),
    }
}

/// The account and its name with its host's.
async fn named(state: &AppState, id: i64) -> Result<(Account, String), Response> {
    let registry = state.accounts.registry();
    let found = async {
        let account = registry.account(AccountId::new(id)).await?;
        let host = registry.host(account.host_id).await?;
        let name = format!("{} / {}", host.label, account.label);
        Ok((account, name))
    };
    found.await.map_err(|e| super::accounts::refused(&e))
}

#[derive(Template)]
#[template(path = "account_drain.html")]
struct DrainPage {
    title: String,
    csrf: String,
    id: i64,
    host: i64,
    since: String,
    /// `None` while the account is not leaving.
    leaving: Option<Leaving>,
    p: DrainPreview,
}

/// `GET /admin/accounts/{id}/drain`: what a drain would do, or how far the
/// account's leaving is.
pub(super) async fn drain(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let (account, name) = match named(&state, id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let (p, leaving) = match tokio::try_join!(
        mirrors.drain_preview(account.id),
        mirrors.leaving(account.id)
    ) {
        Ok(found) => found,
        Err(e) => return refused(e),
    };
    let title = match leaving {
        None => format!("Preview: drain {name}"),
        Some(l) if l.lost => format!("Declared lost: {name}"),
        Some(_) => format!("Draining {name}"),
    };
    render(
        StatusCode::OK,
        &DrainPage {
            title,
            csrf: session.token.csrf_token().to_string(),
            id,
            host: account.host_id.get(),
            since: time(leaving.map(|l| l.since_ms)),
            leaving,
            p,
        },
    )
}

/// `POST /admin/accounts/{id}/drain`. It checks for room again, so it needs
/// no token.
pub(super) async fn start_drain(
    state: State<AppState>,
    session: Extension<OwnerSession>,
    Path(id): Path<i64>,
) -> Response {
    change_drain(state, session, Path((id, "start".to_owned()))).await
}

/// `POST /admin/accounts/{id}/drain/{action}`: pause, resume, or stop it.
pub(super) async fn change_drain(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path((id, action)): Path<(i64, String)>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let account = AccountId::new(id);
    let actor = session.grant.actor(Vec::new());
    let result = match action.as_str() {
        "start" => mirrors.start_drain(account, &actor).await,
        "pause" => mirrors.set_drain_paused(account, true, &actor).await,
        "resume" => mirrors.set_drain_paused(account, false, &actor).await,
        "stop" => mirrors.stop_drain(account, &actor).await,
        _ => return message(StatusCode::NOT_FOUND, "Not found", "No such action."),
    };
    match result {
        Ok(()) => see_drain(id),
        Err(e) => refused(e),
    }
}

#[derive(Template)]
#[template(path = "account_lost.html")]
struct LossPage {
    title: String,
    csrf: String,
    id: i64,
    host: i64,
    p: LossPreview,
    /// The first of the versions that would become unreadable.
    unreadable: Vec<(String, i64)>,
}

/// `GET /admin/accounts/{id}/lost`: what declaring it lost would give up.
pub(super) async fn loss(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
) -> Response {
    let (dav, mirrors) = match services(&state) {
        Ok(services) => services,
        Err(response) => return response,
    };
    let (account, name) = match named(&state, id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if matches!(
        account.lifecycle,
        Lifecycle::DeclaredLost | Lifecycle::Removed
    ) {
        return see_drain(id);
    }
    let p = match mirrors.loss_preview(account.id).await {
        Ok(preview) => preview,
        Err(e) => return refused(e),
    };
    let mut unreadable = Vec::new();
    for &version in p.impact.unreadable.iter().take(LOST_SHOWN) {
        match dav.namespace().version_owner(version).await {
            Ok(owner) => unreadable.push((
                owner.map(|o| o.path.to_string()).unwrap_or_default(),
                version.get(),
            )),
            Err(e) => return internal_error("loss preview", &e),
        }
    }
    render(
        StatusCode::OK,
        &LossPage {
            title: format!("Preview: declare {name} lost"),
            csrf: session.token.csrf_token().to_string(),
            id,
            host: account.host_id.get(),
            p,
            unreadable,
        },
    )
}

#[derive(serde::Deserialize)]
pub(super) struct LossForm {
    #[serde(default)]
    token: String,
}

/// `POST /admin/accounts/{id}/lost`: a previewed loss.
pub(super) async fn declare_lost(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
    Form(form): Form<LossForm>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let Some(token) = PreviewToken::parse(&form.token) else {
        return message(
            StatusCode::BAD_REQUEST,
            "Not changed",
            "The loss was not previewed.",
        );
    };
    let actor = session.grant.actor(Vec::new());
    match mirrors
        .declare_lost(AccountId::new(id), token, &actor)
        .await
    {
        Ok(()) => see_drain(id),
        Err(e) => refused(e),
    }
}

/// `POST /admin/accounts/{id}/returned`: takes a lost account back and opens
/// it. Whether it opened shows on its host's page.
pub(super) async fn returned(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
) -> Response {
    let (dav, mirrors) = match services(&state) {
        Ok(services) => services,
        Err(response) => return response,
    };
    let (account, _) = match named(&state, id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let actor = session.grant.actor(Vec::new());
    if let Err(e) = mirrors.account_returned(account.id, &actor).await {
        return refused(e);
    }
    let admin = &state.accounts;
    let opened = dav
        .pool()
        .backends()
        .activate(admin.registry(), admin.plugins(), account.id)
        .await;
    if let Err(e) = opened {
        return super::accounts::refused(&e);
    }
    nudge(&state);
    see_host(account.host_id)
}
