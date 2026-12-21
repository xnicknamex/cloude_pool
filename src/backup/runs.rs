//! Backup runs (M4-4): each manual or scheduled run is recorded with what
//! failed and why, so a destination that cannot be reached is reported,
//! never silent. The daemon runs backups through one [`BackupHandle`]:
//! when the schedule says so, and when the owner asks. One run at a time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::SqliteConnection;
use tokio::sync::Notify;

use super::{BackupError, Backups, Destination, to_i64, to_u64};
use crate::hosts::AccountId;
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};

/// Runs kept in the record.
const KEEP_RUNS: i64 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Manual,
    Scheduled,
}

impl Trigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Scheduled => "scheduled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// Every destination holds the checkpoint.
    Complete,
    /// At least one destination holds it; others failed.
    Partial,
    /// No checkpoint was completed.
    Failed,
}

impl RunOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Failed => "failed",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "complete" => Self::Complete,
            "partial" => Self::Partial,
            "failed" => Self::Failed,
            _ => return None,
        })
    }
}

/// One recorded backup run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupRun {
    pub trigger: Trigger,
    pub started_at_ms: i64,
    pub seq: Option<u64>,
    pub outcome: RunOutcome,
    /// What failed, one destination or error per line; empty if nothing.
    pub detail: String,
}

/// One copy of a checkpoint and its state (`planned`, `stored`, `absent`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyInfo {
    pub destination: Destination,
    pub state: String,
}

/// A checkpoint and its copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointInfo {
    pub seq: u64,
    /// `writing`, `complete`, `failed`, or `retired`.
    pub state: String,
    pub created_at_ms: i64,
    pub plaintext_len: Option<u64>,
    pub copies: Vec<CopyInfo>,
}

impl Backups {
    /// Whether a backup is running now.
    pub fn is_running(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    /// Runs a backup and records its outcome. `None` when nothing ran:
    /// no destination is configured (backups are off), or a backup is
    /// already running.
    pub async fn run(
        &self,
        trigger: Trigger,
        now_ms: i64,
    ) -> Result<Option<BackupRun>, BackupError> {
        let (seq, outcome, lines) = match self.backup_now().await {
            Ok(report) => {
                let outcome = if report.stored.is_empty() {
                    RunOutcome::Failed
                } else if report.failed.is_empty() {
                    RunOutcome::Complete
                } else {
                    RunOutcome::Partial
                };
                let failed = report.failed.into_iter().map(|(d, r)| (Some(d), r));
                (Some(report.seq), outcome, failed.collect())
            }
            Err(BackupError::NotConfigured | BackupError::InProgress) => return Ok(None),
            // A checkpoint it started is marked failed in the checkpoints.
            Err(e) => (None, RunOutcome::Failed, vec![(None, e.to_string())]),
        };
        let run = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let mut detail = Vec::new();
                for (destination, reason) in &lines {
                    let named = match destination {
                        Some(d) => format!("{}: ", describe(conn, d).await?),
                        None => String::new(),
                    };
                    detail.push(format!("{named}{reason}"));
                }
                let detail = detail.join("\n");
                sqlx::query(
                    "INSERT INTO backup_runs (trigger, started_at_ms, seq, outcome, detail) \
                     VALUES (?, ?, ?, ?, ?)",
                )
                .bind(trigger.as_str())
                .bind(now_ms)
                .bind(seq.map(to_i64).transpose()?)
                .bind(outcome.as_str())
                .bind(&detail)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "DELETE FROM backup_runs WHERE id <= (SELECT MAX(id) FROM backup_runs) - ?",
                )
                .bind(KEEP_RUNS)
                .execute(&mut *conn)
                .await?;
                Ok::<_, BackupError>(BackupRun {
                    trigger,
                    started_at_ms: now_ms,
                    seq,
                    outcome,
                    detail,
                })
            },
        )
        .await?;
        Ok(Some(run))
    }

    /// Whether a scheduled run is due at `now_ms`: a schedule and a
    /// destination are set, and the last run started a whole interval ago.
    pub async fn due(&self, now_ms: i64) -> Result<bool, BackupError> {
        let settings = self.settings().await?;
        let Some(minutes) = settings.schedule_minutes else {
            return Ok(false);
        };
        if settings.local_dir.is_none() && settings.accounts.is_empty() {
            return Ok(false);
        }
        let last: Option<i64> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok::<_, BackupError>(
                    sqlx::query_scalar("SELECT MAX(started_at_ms) FROM backup_runs")
                        .fetch_one(&mut *conn)
                        .await?,
                )
            },
        )
        .await?;
        let interval = i64::from(minutes) * 60_000;
        Ok(last.is_none_or(|last| now_ms.saturating_sub(last) >= interval))
    }

    /// The newest `limit` runs, newest first.
    pub async fn runs(&self, limit: u32) -> Result<Vec<BackupRun>, BackupError> {
        type Row = (String, i64, Option<i64>, String, String);
        let rows: Vec<Row> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok::<_, BackupError>(
                    sqlx::query_as(
                        "SELECT trigger, started_at_ms, seq, outcome, detail FROM backup_runs \
                         ORDER BY id DESC LIMIT ?",
                    )
                    .bind(i64::from(limit))
                    .fetch_all(&mut *conn)
                    .await?,
                )
            },
        )
        .await?;
        rows.into_iter()
            .map(|(trigger, started_at_ms, seq, outcome, detail)| {
                Ok(BackupRun {
                    trigger: match trigger.as_str() {
                        "manual" => Trigger::Manual,
                        "scheduled" => Trigger::Scheduled,
                        _ => return Err(BackupError::Corrupt(format!("run trigger {trigger}"))),
                    },
                    started_at_ms,
                    seq: seq.map(to_u64).transpose()?,
                    outcome: RunOutcome::parse(&outcome)
                        .ok_or_else(|| BackupError::Corrupt(format!("run outcome {outcome}")))?,
                    detail,
                })
            })
            .collect()
    }

    /// The newest `limit` checkpoints with their copies, newest first.
    pub async fn checkpoints(&self, limit: u32) -> Result<Vec<CheckpointInfo>, BackupError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let rows: Vec<(i64, String, i64, Option<i64>)> = sqlx::query_as(
                    "SELECT seq, state, created_at_ms, plaintext_len FROM checkpoints \
                     ORDER BY seq DESC LIMIT ?",
                )
                .bind(i64::from(limit))
                .fetch_all(&mut *conn)
                .await?;
                let mut out = Vec::with_capacity(rows.len());
                for (seq, state, created_at_ms, len) in rows {
                    let copies: Vec<(Option<i64>, Option<String>, String)> = sqlx::query_as(
                        "SELECT account_id, local_dir, state FROM checkpoint_copies \
                         WHERE seq = ? ORDER BY id",
                    )
                    .bind(seq)
                    .fetch_all(&mut *conn)
                    .await?;
                    let copies = copies
                        .into_iter()
                        .map(|(account, dir, state)| {
                            let destination = match (account, dir) {
                                (Some(a), _) => Destination::Account(AccountId::new(a)),
                                (None, Some(d)) => Destination::Local(d.into()),
                                (None, None) => {
                                    return Err(BackupError::Corrupt("copy destination".into()));
                                }
                            };
                            Ok(CopyInfo { destination, state })
                        })
                        .collect::<Result<_, _>>()?;
                    out.push(CheckpointInfo {
                        seq: to_u64(seq)?,
                        state,
                        created_at_ms,
                        plaintext_len: len.map(to_u64).transpose()?,
                        copies,
                    });
                }
                Ok(out)
            },
        )
        .await
    }
}

/// A destination in words: the folder, or the account with its host.
pub(crate) async fn describe(
    conn: &mut SqliteConnection,
    destination: &Destination,
) -> Result<String, BackupError> {
    Ok(match destination {
        Destination::Local(dir) => format!("folder {}", dir.display()),
        Destination::Account(id) => {
            let names: Option<(String, String)> = sqlx::query_as(
                "SELECT h.label, a.label FROM accounts a JOIN hosts h ON h.id = a.host_id \
                 WHERE a.id = ?",
            )
            .bind(id.get())
            .fetch_optional(&mut *conn)
            .await?;
            match names {
                Some((host, account)) => format!("account {account} on {host}"),
                None => format!("account {}", id.get()),
            }
        }
    })
}

/// The daemon's way to run backups. Clones share one [`Backups`].
#[derive(Clone, Debug)]
pub struct BackupHandle {
    backups: Arc<Backups>,
    requested: Arc<AtomicBool>,
    wake: Arc<Notify>,
}

impl BackupHandle {
    pub fn new(backups: Backups) -> Self {
        Self {
            backups: Arc::new(backups),
            requested: Arc::new(AtomicBool::new(false)),
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn backups(&self) -> &Backups {
        &self.backups
    }

    /// Asks the daemon for a run now; it starts within [`Self::wait`].
    pub fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// Whether a run is requested or running.
    pub fn busy(&self) -> bool {
        self.requested.load(Ordering::SeqCst) || self.backups.is_running()
    }

    /// Waits for a request, or `tick` at most.
    pub async fn wait(&self, tick: Duration) {
        let _ = tokio::time::timeout(tick, self.wake.notified()).await;
    }

    /// One daemon step at `now_ms`: the requested run, else a due
    /// scheduled one, else nothing.
    pub async fn step(&self, now_ms: i64) -> Result<Option<BackupRun>, BackupError> {
        if self.requested.swap(false, Ordering::SeqCst) {
            return self.backups.run(Trigger::Manual, now_ms).await;
        }
        if self.backups.due(now_ms).await? {
            return self.backups.run(Trigger::Scheduled, now_ms).await;
        }
        Ok(None)
    }
}
