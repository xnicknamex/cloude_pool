//! Mirror pages (M5-4, ADR 0013 section 5): the policy card of a file's or
//! folder's page, the preview every policy change and repair goes through,
//! and the job list. Only an owner session reaches these routes. A preview
//! changes nothing; confirming sends its token back, and the change is
//! refused if the policy or the affected versions differ by then.

use std::collections::{BTreeMap, BTreeSet};

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::dav::Dav;
use super::dav::href::href_under;
use super::files::{self, PREFIX, message};
use super::guard::OwnerSession;
use super::html::render;
use super::{AppState, internal_error, see_other};
use crate::clock::utc_text;
use crate::hosts::HostId;
use crate::mirrors::{
    Below, HostBelow, Job, JobKind, JobState, MirrorChange, MirrorError, MirrorPreview, Mirrors,
    PreviewToken, RepairPreview, WORKERS,
};
use crate::namespace::{MirrorChoice, NamespacePath, Node, NodeKind};

/// Jobs per page of the list.
const PAGE: u32 = 50;
/// Unsafe versions a preview names.
const UNSAFE_SHOWN: usize = 20;
/// Open jobs per host a file's page lists.
const JOBS_SHOWN: usize = 5;

/// The mirror policy of one entry, as part of its page.
pub(super) struct Card {
    pub(super) is_dir: bool,
    /// Nothing is targeted: writes are refused.
    pub(super) no_target: bool,
    /// The subtree is too large to total.
    pub(super) too_large: bool,
    pub(super) counted_at: String,
    pub(super) rows: Vec<CardRow>,
}

pub(super) struct CardRow {
    pub(super) host: i64,
    pub(super) label: String,
    pub(super) target: bool,
    pub(super) choice: &'static str,
    /// For a folder: own choices below it.
    pub(super) below: String,
    /// For a folder: what the host holds of the files below.
    pub(super) copies: String,
    pub(super) problem: bool,
    pub(super) jobs: Vec<String>,
}

fn choice_text(choice: Option<MirrorChoice>) -> &'static str {
    match choice {
        None => "inherit",
        Some(MirrorChoice::Include) => "include",
        Some(MirrorChoice::Exclude) => "exclude",
    }
}

fn parse_choice(text: &str) -> Option<Option<MirrorChoice>> {
    match text {
        "inherit" => Some(None),
        "include" => Some(Some(MirrorChoice::Include)),
        "exclude" => Some(Some(MirrorChoice::Exclude)),
        _ => None,
    }
}

/// "copy of version 7: blocked (too few accounts)".
fn job_text(job: &Job) -> String {
    let mut text = format!(
        "{} of version {}: {}",
        job.kind.as_str(),
        job.version.get(),
        job.state.as_str()
    );
    if !job.detail.is_empty() {
        text.push_str(&format!(" ({})", job.detail));
    }
    text
}

/// The first of `host`'s jobs in words, and how many more there are.
fn job_lines(jobs: &[Job], host: HostId) -> Vec<String> {
    let mut own = jobs.iter().filter(|j| j.host == host);
    let mut lines: Vec<String> = own.by_ref().take(JOBS_SHOWN).map(job_text).collect();
    let more = own.count();
    if more > 0 {
        lines.push(format!("and {more} more"));
    }
    lines
}

/// What a host holds of a folder's files, and whether that is a problem.
fn below_text(b: &HostBelow) -> (String, bool) {
    let mut parts = Vec::new();
    if b.files > 0 {
        parts.push(format!(
            "{} of {} files complete ({} of {} bytes)",
            b.complete, b.files, b.complete_bytes, b.bytes
        ));
    }
    for (n, what) in [
        (b.away, "complete but partly on unavailable accounts"),
        (b.partial, "partial"),
        (b.missing, "without a copy"),
        (b.leftover, "not targeted but still with shards here"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    }
    if parts.is_empty() {
        parts.push("no files with content".to_owned());
    }
    (parts.join("; "), b.complete < b.files || b.leftover > 0)
}

/// The policy card of the entry at `path`; `jobs` are a file's open jobs.
pub(super) async fn card(
    state: &AppState,
    dav: &Dav,
    mirrors: &Mirrors,
    path: &NamespacePath,
    node: &Node,
    jobs: &[Job],
) -> Result<Card, Response> {
    let fail = |e: &dyn std::fmt::Display| internal_error("mirror policy", e);
    let is_dir = node.kind == NodeKind::Directory;
    let ns = dav.namespace();
    let targets = ns.mirror_targets(path).await.map_err(|e| fail(&e))?;
    let choices = ns.mirror_choices(path).await.map_err(|e| fail(&e))?;
    let hosts = dav.registry().hosts().await.map_err(|e| fail(&e))?;
    let mut too_large = false;
    let mut totals = BTreeMap::new();
    if is_dir {
        match mirrors.below(path).await.map_err(|e| fail(&e))? {
            Below::Counted(counted) => totals.extend(counted.into_iter().map(|b| (b.host, b))),
            Below::TooLarge => too_large = true,
        }
    }
    let rows = hosts
        .into_iter()
        .map(|host| {
            let mut row = CardRow {
                host: host.id.get(),
                label: host.label,
                target: targets.contains(&host.id),
                choice: choice_text(choices.get(&host.id).copied()),
                below: String::new(),
                copies: String::new(),
                problem: false,
                jobs: job_lines(jobs, host.id),
            };
            if let Some(b) = totals.get(&host.id) {
                (row.copies, row.problem) = below_text(b);
                if b.includes + b.excludes > 0 {
                    row.below = format!("{} include, {} exclude", b.includes, b.excludes);
                }
                if b.jobs > 0 {
                    row.jobs = vec![format!("{} open, {} blocked", b.jobs, b.blocked)];
                }
            }
            row
        })
        .collect();
    Ok(Card {
        is_dir,
        no_target: targets.is_empty(),
        too_large,
        counted_at: utc_text(state.clock.unix_ms().unwrap_or_default()),
        rows,
    })
}

/// The pool's services, or the page that says there is no data key.
pub(super) fn services(state: &AppState) -> Result<(&Dav, &Mirrors), Response> {
    match (state.dav.as_deref(), state.mirrors.as_deref()) {
        (Some(dav), Some(mirrors)) => Ok((dav, mirrors)),
        _ => Err(files::no_data_key()),
    }
}

/// A refused mirror action as a page; nothing changed.
pub(super) fn refused(error: MirrorError) -> Response {
    let (status, text) = match error {
        MirrorError::Namespace(e) => return files::refused(e),
        MirrorError::PreviewChanged => (
            StatusCode::CONFLICT,
            "The policy or the affected files changed since the preview. Preview it again."
                .to_owned(),
        ),
        MirrorError::TooFewMirrors { .. }
        | MirrorError::WrongState { .. }
        | MirrorError::DrainBlocked(_)
        | MirrorError::WrongLifecycle { .. } => (StatusCode::CONFLICT, format!("{error}.")),
        MirrorError::InvalidWorkers
        | MirrorError::InvalidScrubDays
        | MirrorError::InvalidGraceDays
        | MirrorError::InvalidAlertHours => (StatusCode::BAD_REQUEST, format!("{error}.")),
        MirrorError::JobNotFound(_) | MirrorError::AccountNotFound(_) => {
            (StatusCode::NOT_FOUND, format!("{error}."))
        }
        _ => return internal_error("mirrors", &error),
    };
    message(status, "Not changed", &text)
}

fn bad(what: &str) -> Response {
    message(StatusCode::BAD_REQUEST, "Not changed", what)
}

/// One policy change as its form names it, for the preview and, with the
/// preview's token, for the confirmation.
#[derive(serde::Deserialize)]
pub(super) struct ChangeForm {
    path: String,
    host: i64,
    choice: String,
    /// Not empty: replace the choices below, too.
    #[serde(default)]
    below: String,
    #[serde(default)]
    token: String,
}

impl ChangeForm {
    fn parse(&self) -> Result<(NamespacePath, HostId, MirrorChange), Response> {
        let path = NamespacePath::parse(&self.path).map_err(|_| bad("The path is not valid."))?;
        let choice = parse_choice(&self.choice)
            .ok_or_else(|| bad("Choose inherit, include, or exclude."))?;
        let change = MirrorChange {
            choice,
            replace_below: !self.below.is_empty(),
        };
        Ok((path, HostId::new(self.host), change))
    }
}

struct UnsafeRow {
    path: String,
    version: i64,
    keeps: usize,
}

#[derive(Template)]
#[template(path = "mirror_preview.html")]
struct PreviewPage {
    title: String,
    csrf: String,
    entry_href: String,
    path: String,
    host: i64,
    host_label: String,
    choice: &'static str,
    below: bool,
    token: String,
    was_target: bool,
    p: MirrorPreview,
    targets: String,
    /// Starting: why its jobs would be blocked for now.
    blocked: Vec<String>,
    unsafe_rows: Vec<UnsafeRow>,
    unsafe_more: u64,
    /// Why it cannot be confirmed.
    refusal: Option<String>,
}

/// Why a host's new copies would be blocked now, as far as it is known.
fn blocked_reasons(p: &MirrorPreview) -> Vec<String> {
    let mut reasons = Vec::new();
    if p.accounts_usable < usize::from(p.accounts_needed) {
        reasons.push(format!(
            "{} accounts of the host can take data now, and the largest of these files needs {}",
            p.accounts_usable, p.accounts_needed
        ));
    }
    if p.free_bytes < p.object_bytes {
        reasons.push(format!(
            "its accounts have {} bytes free, and {} are needed",
            p.free_bytes, p.object_bytes
        ));
    }
    reasons
}

/// `GET /admin/mirrors/preview?path=&host=&choice=&below=`.
pub(super) async fn preview(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(form): Form<ChangeForm>,
) -> Response {
    let (dav, mirrors) = match services(&state) {
        Ok(services) => services,
        Err(response) => return response,
    };
    let (path, host, change) = match form.parse() {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let p = match mirrors.preview(&path, host, change).await {
        Ok(preview) => preview,
        Err(e) => return refused(e),
    };
    let hosts = match dav.registry().hosts().await {
        Ok(hosts) => hosts,
        Err(e) => return internal_error("mirror preview", &e),
    };
    let label = |id: HostId| {
        hosts
            .iter()
            .find(|h| h.id == id)
            .map_or_else(String::new, |h| h.label.clone())
    };
    let names = |ids: &BTreeSet<HostId>| {
        let names: Vec<String> = ids.iter().map(|&id| label(id)).collect();
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    };
    let mut unsafe_rows = Vec::new();
    for &(version, keeps) in p.first_unsafe.iter().take(UNSAFE_SHOWN) {
        match dav.namespace().version_owner(version).await {
            Ok(owner) => unsafe_rows.push(UnsafeRow {
                path: owner.map(|o| o.path.to_string()).unwrap_or_default(),
                version: version.get(),
                keeps,
            }),
            Err(e) => return internal_error("mirror preview", &e),
        }
    }
    let refusal = if p.unsafe_versions > 0 {
        Some(format!(
            "{} versions would keep fewer than {} other complete mirrors. Mirror them to more \
             hosts first.",
            p.unsafe_versions, p.min_complete_mirrors
        ))
    } else if !p.targeted && p.targets.is_empty() {
        Some("No host would be left to store new files here.".to_owned())
    } else {
        None
    };
    render(
        StatusCode::OK,
        &PreviewPage {
            title: "Preview".to_owned(),
            csrf: session.token.csrf_token().to_string(),
            entry_href: href_under(PREFIX, &path, false),
            path: path.to_string(),
            host: host.get(),
            host_label: label(host),
            choice: choice_text(change.choice),
            below: change.replace_below,
            token: p.token.to_hex(),
            was_target: p.targets_now.contains(&host),
            targets: names(&p.targets),
            blocked: if p.targeted {
                blocked_reasons(&p)
            } else {
                Vec::new()
            },
            unsafe_more: p.unsafe_versions.saturating_sub(unsafe_rows.len() as u64),
            unsafe_rows,
            refusal,
            p,
        },
    )
}

/// `POST /admin/mirrors/confirm`: a previewed change.
pub(super) async fn confirm(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(form): Form<ChangeForm>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let (path, host, change) = match form.parse() {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let Some(token) = PreviewToken::parse(&form.token) else {
        return bad("The change was not previewed.");
    };
    let actor = session.grant.actor(Vec::new());
    match mirrors.confirm(&path, host, change, token, &actor).await {
        Ok(_) => to_entry(&path),
        Err(e) => refused(e),
    }
}

/// 303 to the page of `path`.
fn to_entry(path: &NamespacePath) -> Response {
    match HeaderValue::try_from(href_under(PREFIX, path, false)) {
        Ok(location) => (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response(),
        Err(e) => internal_error("mirror redirect", &e),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct RepairForm {
    path: String,
    host: i64,
}

#[derive(Template)]
#[template(path = "mirror_repair.html")]
struct RepairPage {
    title: &'static str,
    csrf: String,
    entry_href: String,
    path: String,
    host: i64,
    host_label: String,
    p: RepairPreview,
}

/// `GET /admin/mirrors/repair?path=&host=`: what a repair would check.
pub(super) async fn repair_preview(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(form): Form<RepairForm>,
) -> Response {
    let (dav, mirrors) = match services(&state) {
        Ok(services) => services,
        Err(response) => return response,
    };
    let Ok(path) = NamespacePath::parse(&form.path) else {
        return bad("The path is not valid.");
    };
    let host = HostId::new(form.host);
    let p = match mirrors.repair_preview(&path, host).await {
        Ok(preview) => preview,
        Err(e) => return refused(e),
    };
    let host_label = match dav.registry().host(host).await {
        Ok(host) => host.label,
        Err(e) => return internal_error("repair preview", &e),
    };
    render(
        StatusCode::OK,
        &RepairPage {
            title: "Repair",
            csrf: session.token.csrf_token().to_string(),
            entry_href: href_under(PREFIX, &path, false),
            path: path.to_string(),
            host: form.host,
            host_label,
            p,
        },
    )
}

/// `POST /admin/mirrors/repair`: queues it. A repair replaces only missing
/// and invalid shards, so it needs no token.
pub(super) async fn repair(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(form): Form<RepairForm>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let Ok(path) = NamespacePath::parse(&form.path) else {
        return bad("The path is not valid.");
    };
    let actor = session.grant.actor(Vec::new());
    match mirrors.repair(&path, HostId::new(form.host), &actor).await {
        Ok(_) => to_entry(&path),
        Err(e) => refused(e),
    }
}

struct StateLink {
    name: &'static str,
    jobs: u64,
    selected: bool,
}

struct JobView {
    id: i64,
    href: String,
    path: String,
    version: String,
    host: String,
    kind: &'static str,
    state: &'static str,
    problem: bool,
    progress: String,
    detail: String,
    retry_at: String,
    updated: String,
    can_cancel: bool,
    can_retry: bool,
}

#[derive(Template)]
#[template(path = "jobs.html")]
struct JobsPage {
    title: &'static str,
    csrf: String,
    states: Vec<StateLink>,
    all_selected: bool,
    jobs: Vec<JobView>,
    next: Option<String>,
    workers: u32,
    workers_max: u32,
}

#[derive(serde::Deserialize)]
pub(super) struct JobsQuery {
    #[serde(default)]
    state: String,
    before: Option<i64>,
}

/// `GET /admin/mirrors?state=&before=`: the jobs, newest first.
pub(super) async fn jobs(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(query): Form<JobsQuery>,
) -> Response {
    let (dav, mirrors) = match services(&state) {
        Ok(services) => services,
        Err(response) => return response,
    };
    let filter = match query.state.as_str() {
        "" => None,
        name => match JobState::parse(name) {
            Ok(state) => Some(state),
            Err(_) => return bad("There is no such job state."),
        },
    };
    let (counts, workers, page) = match (
        mirrors.job_counts().await,
        mirrors.workers().await,
        mirrors.jobs_page(filter, query.before, PAGE).await,
    ) {
        (Ok(c), Ok(w), Ok(p)) => (c, w, p),
        (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => return internal_error("mirror jobs", &e),
    };
    let next = (page.len() == PAGE as usize)
        .then(|| page.last())
        .flatten()
        .map(|last| format!("/admin/mirrors?state={}&before={}", query.state, last.id));
    let hosts: BTreeMap<HostId, String> = match dav.registry().hosts().await {
        Ok(hosts) => hosts.into_iter().map(|h| (h.id, h.label)).collect(),
        Err(e) => return internal_error("mirror jobs", &e),
    };
    let mut jobs = Vec::with_capacity(page.len());
    for job in page {
        match job_view(dav, &hosts, job).await {
            Ok(view) => jobs.push(view),
            Err(response) => return response,
        }
    }
    let states = [
        JobState::Queued,
        JobState::Running,
        JobState::Blocked,
        JobState::Done,
        JobState::Cancelled,
    ]
    .map(|s| StateLink {
        name: s.as_str(),
        jobs: counts.iter().find(|(c, _)| *c == s).map_or(0, |c| c.1),
        selected: filter == Some(s),
    });
    render(
        StatusCode::OK,
        &JobsPage {
            title: "Mirror jobs",
            csrf: session.token.csrf_token().to_string(),
            states: states.into(),
            all_selected: filter.is_none(),
            jobs,
            next,
            workers,
            workers_max: *WORKERS.end(),
        },
    )
}

async fn job_view(
    dav: &Dav,
    hosts: &BTreeMap<HostId, String>,
    job: Job,
) -> Result<JobView, Response> {
    let fail = |e: &dyn std::fmt::Display| internal_error("mirror jobs", e);
    let owner = dav
        .namespace()
        .version_owner(job.version)
        .await
        .map_err(|e| fail(&e))?;
    let open = matches!(
        job.state,
        JobState::Queued | JobState::Running | JobState::Blocked
    );
    let progress = if open {
        let copies = dav
            .pool()
            .host_copies(job.version)
            .await
            .map_err(|e| fail(&e))?;
        let copy = copies.iter().find(|c| c.host == job.host);
        progress_text(job.kind, copy.map(|c| (c.stored, c.unknown, c.expected)))
    } else {
        String::new()
    };
    let (path, href, version) = match owner {
        Some(o) => (
            o.path.to_string(),
            if o.deleted {
                String::new()
            } else {
                href_under(PREFIX, &o.path, false)
            },
            match (o.deleted, o.current) {
                (true, _) => format!("{}, file deleted", job.version.get()),
                (false, true) => format!("{}, current", job.version.get()),
                (false, false) => format!("{}, older", job.version.get()),
            },
        ),
        None => (String::new(), String::new(), job.version.get().to_string()),
    };
    Ok(JobView {
        id: job.id,
        href,
        path,
        version,
        host: hosts.get(&job.host).cloned().unwrap_or_default(),
        kind: job.kind.as_str(),
        state: job.state.as_str(),
        problem: job.state == JobState::Blocked,
        progress,
        detail: job.detail,
        retry_at: job.retry_at_ms.map(utc_text).unwrap_or_default(),
        updated: utc_text(job.updated_at_ms),
        can_cancel: open,
        can_retry: matches!(job.state, JobState::Blocked | JobState::Cancelled),
    })
}

/// How far an open job is, from its host's (stored, outcome unknown or being
/// deleted, expected) shards; `None` when the host has none on record.
fn progress_text(kind: JobKind, copy: Option<(u64, u64, u64)>) -> String {
    match (kind, copy) {
        (JobKind::Remove, None) => "nothing left to delete".to_owned(),
        (JobKind::Remove, Some((stored, unknown, _))) => {
            format!("{} shards left to delete", stored + unknown)
        }
        (_, None) => "nothing stored yet".to_owned(),
        (_, Some((stored, _, expected))) => format!("{stored} of {expected} shards stored"),
    }
}

/// `POST /admin/mirrors/jobs/{id}/{cancel|retry}`.
pub(super) async fn job_action(
    State(state): State<AppState>,
    Path((id, action)): Path<(i64, String)>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    let result = match action.as_str() {
        "cancel" => mirrors.cancel(id).await,
        "retry" => mirrors.retry(id).await,
        _ => return super::not_found().await,
    };
    match result {
        Ok(()) => see_other("/admin/mirrors"),
        Err(e) => refused(e),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct Workers {
    workers: u32,
}

/// `POST /admin/mirrors/workers`: files mirrored at once, from the next
/// worker step on.
pub(super) async fn set_workers(
    State(state): State<AppState>,
    Form(form): Form<Workers>,
) -> Response {
    let mirrors = match services(&state) {
        Ok((_, mirrors)) => mirrors,
        Err(response) => return response,
    };
    match mirrors.set_workers(form.workers).await {
        Ok(()) => see_other("/admin/mirrors"),
        Err(e) => refused(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_totals_name_every_kind_of_gap() {
        let whole = HostBelow {
            host: HostId::new(1),
            files: 3,
            bytes: 30,
            complete: 3,
            complete_bytes: 30,
            away: 0,
            partial: 0,
            missing: 0,
            leftover: 0,
            includes: 0,
            excludes: 0,
            jobs: 0,
            blocked: 0,
        };
        let text = "3 of 3 files complete (30 of 30 bytes)";
        assert_eq!(below_text(&whole), (text.to_owned(), false));
        let gaps = HostBelow {
            files: 6,
            away: 1,
            partial: 1,
            missing: 1,
            leftover: 2,
            ..whole
        };
        let (text, problem) = below_text(&gaps);
        assert!(problem);
        for part in [
            "3 of 6",
            "1 complete but partly on unavailable accounts",
            "1 partial",
            "1 without a copy",
            "2 not targeted but still with shards here",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[test]
    fn progress_counts_up_for_copies_and_down_for_removals() {
        assert_eq!(
            progress_text(JobKind::Copy, Some((4, 1, 10))),
            "4 of 10 shards stored"
        );
        assert_eq!(
            progress_text(JobKind::Remove, Some((4, 1, 10))),
            "5 shards left to delete"
        );
        assert_eq!(progress_text(JobKind::Repair, None), "nothing stored yet");
    }
}
