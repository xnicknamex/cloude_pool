//! The backup page (M4-4, ADR 0008): settings over the backup service,
//! "back up now", the newest checkpoints with each copy's state, the
//! recorded runs with what failed, and the recovery point's age. Runs
//! happen in the daemon's one backup task, never in a request. Restore
//! stays an offline CLI operation.

use std::collections::HashMap;
use std::path::PathBuf;

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;

use super::guard::OwnerSession;
use super::html::render;
use super::{AppState, internal_error, see_other};
use crate::backup::{BackupError, BackupSettings, Destination, RunOutcome, Trigger};
use crate::clock::utc_text;
use crate::hosts::{AccountId, Lifecycle};

/// Checkpoints and runs shown.
const SHOWN: u32 = 10;
/// Schedule choices in minutes; `None` is no schedule.
const SCHEDULES: [(Option<u32>, &str); 6] = [
    (None, "off"),
    (Some(60), "every hour"),
    (Some(360), "every 6 hours"),
    (Some(720), "every 12 hours"),
    (Some(1440), "daily"),
    (Some(10080), "weekly"),
];

#[derive(Template)]
#[template(path = "message.html")]
struct Message<'a> {
    title: &'a str,
    message: &'a str,
}

fn message(status: StatusCode, title: &str, message: &str) -> Response {
    render(status, &Message { title, message })
}

fn no_keys() -> Response {
    message(
        StatusCode::NOT_IMPLEMENTED,
        "No data key",
        "Backups are available once the pool's keys exist (cloude_pool init-keys).",
    )
}

struct Choice {
    value: String,
    label: String,
    selected: bool,
}

struct Copy {
    destination: String,
    state: String,
    problem: bool,
}

struct CheckpointRow {
    seq: u64,
    state: String,
    problem: bool,
    created: String,
    bytes: String,
    copies: Vec<Copy>,
}

struct RunRow {
    started: String,
    trigger: &'static str,
    outcome: &'static str,
    problem: bool,
    seq: String,
    failures: Vec<String>,
}

#[derive(Template)]
#[template(path = "backups.html")]
struct BackupsPage {
    title: &'static str,
    csrf: String,
    off: bool,
    busy: bool,
    recovery: String,
    recovery_problem: bool,
    local_dir: String,
    keep_last: u32,
    schedules: Vec<Choice>,
    accounts: Vec<Choice>,
    checkpoints: Vec<CheckpointRow>,
    runs: Vec<RunRow>,
}

/// "3 h", "2 d": how long ago, roughly.
fn age_text(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    match minutes {
        0..60 => format!("{minutes} min"),
        60..2880 => format!("{} h", minutes / 60),
        _ => format!("{} d", minutes / 1440),
    }
}

/// The newest complete checkpoint and how old it is. A problem when there
/// is none, or when it is older than two scheduled intervals.
fn recovery_point(
    newest: Option<(u64, i64)>,
    now_ms: i64,
    schedule_minutes: Option<u32>,
) -> (String, bool) {
    let Some((seq, at)) = newest else {
        return ("none: no checkpoint is complete yet".to_owned(), true);
    };
    let age = now_ms - at;
    let stale = schedule_minutes.is_some_and(|m| age > 2 * i64::from(m) * 60_000);
    (
        format!("checkpoint {seq}, {} old ({})", age_text(age), utc_text(at)),
        stale,
    )
}

/// `GET /admin/backups`.
pub(super) async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    let Some(handle) = state.backups.as_ref() else {
        return no_keys();
    };
    let backups = handle.backups();
    let (settings, checkpoints, runs) = match (
        backups.settings().await,
        backups.checkpoints(SHOWN).await,
        backups.runs(SHOWN).await,
    ) {
        (Ok(s), Ok(c), Ok(r)) => (s, c, r),
        (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => return internal_error("backup page", &e),
    };
    let registry = state.accounts.registry();
    let mut names = HashMap::new();
    let mut accounts = Vec::new();
    let hosts = match registry.hosts().await {
        Ok(hosts) => hosts,
        Err(e) => return internal_error("backup page", &e),
    };
    for host in hosts {
        let listed = match registry.accounts(host.id).await {
            Ok(listed) => listed,
            Err(e) => return internal_error("backup page", &e),
        };
        for account in listed {
            let name = format!("account {} on {}", account.label, host.label);
            if account.lifecycle != Lifecycle::Removed {
                accounts.push(Choice {
                    value: account.id.get().to_string(),
                    label: name.clone(),
                    selected: settings.accounts.contains(&account.id),
                });
            }
            names.insert(account.id, name);
        }
    }
    let describe = |d: &Destination| match d {
        Destination::Local(dir) => format!("folder {}", dir.display()),
        Destination::Account(id) => names
            .get(id)
            .cloned()
            .unwrap_or_else(|| format!("account {}", id.get())),
    };
    let mut schedules: Vec<Choice> = SCHEDULES
        .iter()
        .map(|&(minutes, label)| Choice {
            value: minutes.map(|m| m.to_string()).unwrap_or_default(),
            label: label.to_owned(),
            selected: minutes == settings.schedule_minutes,
        })
        .collect();
    if let Some(m) = settings.schedule_minutes
        && !schedules.iter().any(|c| c.selected)
    {
        schedules.push(Choice {
            value: m.to_string(),
            label: format!("every {m} minutes"),
            selected: true,
        });
    }
    let now = state.clock.unix_ms().unwrap_or_default();
    let newest = checkpoints
        .iter()
        .find(|c| c.state == "complete")
        .map(|c| (c.seq, c.created_at_ms));
    let (recovery, recovery_problem) = recovery_point(newest, now, settings.schedule_minutes);
    let checkpoints = checkpoints
        .into_iter()
        .map(|c| CheckpointRow {
            seq: c.seq,
            problem: c.state == "failed",
            state: c.state,
            created: utc_text(c.created_at_ms),
            bytes: c.plaintext_len.map(|n| n.to_string()).unwrap_or_default(),
            copies: c
                .copies
                .iter()
                .map(|copy| Copy {
                    destination: describe(&copy.destination),
                    problem: copy.state != "stored",
                    state: copy.state.clone(),
                })
                .collect(),
        })
        .collect();
    let runs = runs
        .into_iter()
        .map(|r| RunRow {
            started: utc_text(r.started_at_ms),
            trigger: match r.trigger {
                Trigger::Manual => "manual",
                Trigger::Scheduled => "scheduled",
            },
            outcome: r.outcome.as_str(),
            problem: r.outcome != RunOutcome::Complete,
            seq: r.seq.map(|s| s.to_string()).unwrap_or_default(),
            failures: r.detail.lines().map(str::to_owned).collect(),
        })
        .collect();
    render(
        StatusCode::OK,
        &BackupsPage {
            title: "Backups",
            csrf: session.token.csrf_token().to_string(),
            off: settings.local_dir.is_none() && settings.accounts.is_empty(),
            busy: handle.busy(),
            recovery,
            recovery_problem,
            local_dir: settings
                .local_dir
                .map(|d| d.display().to_string())
                .unwrap_or_default(),
            keep_last: settings.keep_last,
            schedules,
            accounts,
            checkpoints,
            runs,
        },
    )
}

fn refused(error: &BackupError) -> Response {
    let status = match error {
        BackupError::InvalidLocalDir { .. }
        | BackupError::InvalidKeepLast
        | BackupError::InvalidSchedule => StatusCode::BAD_REQUEST,
        BackupError::LocalDirOverlaps { .. }
        | BackupError::AccountNotFound(_)
        | BackupError::AccountRemoved(_) => StatusCode::CONFLICT,
        _ => return internal_error("backup settings", error),
    };
    message(status, "Not changed", &format!("{error}."))
}

fn bad_form(what: &str) -> Response {
    let text = format!("The form's {what} is not valid.");
    message(StatusCode::BAD_REQUEST, "Not changed", &text)
}

/// `POST /admin/backups/settings`: every setting at once; the next
/// checkpoint uses them.
pub(super) async fn save(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let Some(handle) = state.backups.as_ref() else {
        return no_keys();
    };
    let mut settings = BackupSettings {
        local_dir: None,
        accounts: Vec::new(),
        keep_last: 0,
        schedule_minutes: None,
    };
    for (key, value) in form {
        match key.as_str() {
            "local_dir" if !value.trim().is_empty() => {
                settings.local_dir = Some(PathBuf::from(value.trim()));
            }
            "keep_last" => match value.parse() {
                Ok(n) => settings.keep_last = n,
                Err(_) => return bad_form("number of checkpoints to keep"),
            },
            "schedule" if !value.is_empty() => match value.parse() {
                Ok(n) => settings.schedule_minutes = Some(n),
                Err(_) => return bad_form("schedule"),
            },
            "account" => match value.parse() {
                Ok(id) => settings.accounts.push(AccountId::new(id)),
                Err(_) => return bad_form("account"),
            },
            _ => {}
        }
    }
    match handle.backups().set_settings(&settings).await {
        Ok(()) => see_other("/admin/backups"),
        Err(e) => refused(&e),
    }
}

/// `POST /admin/backups/run`: asks the daemon's backup task for a run.
pub(super) async fn run(State(state): State<AppState>) -> Response {
    let Some(handle) = state.backups.as_ref() else {
        return no_keys();
    };
    match handle.backups().settings().await {
        Ok(s) if s.local_dir.is_none() && s.accounts.is_empty() => message(
            StatusCode::CONFLICT,
            "Backups are off",
            "Choose a folder or accounts for backups first.",
        ),
        Ok(_) => {
            handle.request();
            see_other("/admin/backups")
        }
        Err(e) => internal_error("backup page", &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recovery_point_is_a_problem_when_missing_or_overdue() {
        let hour = 3_600_000;
        assert!(recovery_point(None, 0, None).1);
        let (text, stale) = recovery_point(Some((4, 0)), 3 * hour, Some(60));
        assert!(text.starts_with("checkpoint 4, 3 h old"), "{text}");
        assert!(stale);
        assert!(!recovery_point(Some((4, 0)), 2 * hour, Some(60)).1);
        assert!(!recovery_point(Some((4, 0)), 100 * hour, None).1);
        assert_eq!(age_text(59 * 60_000), "59 min");
        assert_eq!(age_text(3 * 86_400_000), "3 d");
    }
}
