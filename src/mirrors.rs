//! Mirror jobs (M5-2, M5-3, ADR 0013 sections 3 and 4): the reconciler that queues a job
//! for every committed version whose file targets a host without a complete
//! copy, and the bounded worker that runs them through [`Pool::mirror`].
//!
//! Jobs are rows in `mirror_jobs`, one open job per version and host, so a
//! repeated scan or request finds the job it already queued. A job is
//! claimed by raising its attempt in one transaction; only that attempt may
//! add shards (migration 0011), and the pool checks the claim, the file, and
//! the policy again at every effect. A start puts interrupted jobs back in
//! the queue; the pool deletes what their attempt left before trying again.
//! Cancellation stops new work only: finished copies stay, and the policy
//! does not change. A cancelled job is not queued again until the policy
//! generation changes or the owner retries it.
//!
//! The reconciler queues copies only. Repairs are queued by the owner's
//! [`actions`] and for damage the background verification found; removals by
//! the owner only.

mod actions;
mod incidents;
mod leaving;
mod reclaim;
mod scrub;
mod status;

pub use actions::{
    Accepted, MirrorChange, MirrorPreview, PREVIEW_UNSAFE, PreviewToken, RepairPreview,
};
pub use incidents::{ALERT_HOURS, Incident};
pub use leaving::{DrainPreview, Leaving, LossPreview};
pub use status::{AccountFigures, Below, HostBelow, PoolFigures, TOTAL_ENTRIES, TOTAL_OBJECTS};

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::{Mutex, Notify};

use crate::hosts::{AccountId, HostId, Lifecycle};
use crate::metadata::{
    BEGIN_READ, BEGIN_WRITE, MetadataStore, TransactionError, id_list, in_transaction,
};
use crate::namespace::{self, FileVersionId, NamespaceError};
use crate::storage::pool::{GRACE_DAYS, MirrorClaim, MirrorOutcome, Pool, PoolError, SCRUB_DAYS};

/// Versions one reconciler transaction examines.
const SCAN_BATCH: i64 = 500;
/// Jobs one step runs at most.
pub const STEP_JOBS: i64 = 1000;
/// A blocked job is tried again after this long.
pub const RETRY_AFTER_MS: i64 = 15 * 60 * 1000;
/// Files mirrored at once (`mirror_settings.workers`).
pub const WORKERS: std::ops::RangeInclusive<u32> = 1..=16;

#[derive(Debug, thiserror::Error)]
pub enum MirrorError {
    #[error(transparent)]
    Namespace(#[from] NamespaceError),
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error("workers must be between {} and {}", WORKERS.start(), WORKERS.end())]
    InvalidWorkers,
    #[error("days must be between {} and {}", SCRUB_DAYS.start(), SCRUB_DAYS.end())]
    InvalidScrubDays,
    #[error("days must be between {} and {}", GRACE_DAYS.start(), GRACE_DAYS.end())]
    InvalidGraceDays,
    #[error("hours must be between {} and {}", ALERT_HOURS.start(), ALERT_HOURS.end())]
    InvalidAlertHours,
    #[error("the preview is out of date: the policy or the files changed")]
    PreviewChanged,
    #[error("{versions} file versions would keep fewer than {floor} complete mirrors")]
    TooFewMirrors { versions: u64, floor: usize },
    #[error("the account cannot be drained: {0}")]
    DrainBlocked(String),
    #[error("account {} does not exist", .0.get())]
    AccountNotFound(AccountId),
    #[error("account {} is {}; it cannot be {action}", account.get(), state.as_str())]
    WrongLifecycle {
        account: AccountId,
        state: Lifecycle,
        action: &'static str,
    },
    #[error("mirror job {0} does not exist")]
    JobNotFound(i64),
    #[error("mirror job {id} is {state}; only {allowed} jobs can be {action}")]
    WrongState {
        id: i64,
        state: String,
        allowed: &'static str,
        action: &'static str,
    },
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("corrupt metadata: {0}")]
    Corrupt(String),
    #[error("{original}; rollback also failed: {rollback}")]
    RollbackFailed {
        original: Box<MirrorError>,
        rollback: sqlx::Error,
    },
}

impl TransactionError for MirrorError {
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self {
        Self::RollbackFailed {
            original: Box::new(original),
            rollback,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Blocked,
    Done,
    Cancelled,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, MirrorError> {
        Ok(match raw {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "blocked" => Self::Blocked,
            "done" => Self::Done,
            "cancelled" => Self::Cancelled,
            _ => return Err(MirrorError::Corrupt(format!("job state {raw:?}"))),
        })
    }
}

/// What a job does to its host's copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    /// Fill in what the host lacks.
    Copy,
    /// Check every recorded shard, then fill in.
    Repair,
    /// Delete the copy: the owner removed the host.
    Remove,
    /// Move shards off accounts that are drained or declared lost.
    Move,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Repair => "repair",
            Self::Remove => "remove",
            Self::Move => "move",
        }
    }

    fn parse(raw: &str) -> Result<Self, MirrorError> {
        Ok(match raw {
            "copy" => Self::Copy,
            "repair" => Self::Repair,
            "remove" => Self::Remove,
            "move" => Self::Move,
            _ => return Err(MirrorError::Corrupt(format!("job kind {raw:?}"))),
        })
    }
}

/// One mirror job as the owner sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub id: i64,
    pub version: FileVersionId,
    pub host: HostId,
    pub kind: JobKind,
    pub state: JobState,
    /// Policy generation it was queued or last retried at.
    pub generation: u64,
    pub attempt: u32,
    pub detail: String,
    pub retry_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(sqlx::FromRow)]
struct JobRow {
    id: i64,
    version_id: i64,
    host_id: i64,
    kind: String,
    state: String,
    generation: i64,
    attempt: i64,
    detail: String,
    retry_at_ms: Option<i64>,
    updated_at_ms: i64,
}

impl JobRow {
    fn into_job(self) -> Result<Job, MirrorError> {
        Ok(Job {
            id: self.id,
            version: FileVersionId::new(self.version_id),
            host: HostId::new(self.host_id),
            kind: JobKind::parse(&self.kind)?,
            state: JobState::parse(&self.state)?,
            generation: u64::try_from(self.generation)
                .map_err(|_| MirrorError::Corrupt("job generation".into()))?,
            attempt: u32::try_from(self.attempt)
                .map_err(|_| MirrorError::Corrupt("job attempt".into()))?,
            detail: self.detail,
            retry_at_ms: self.retry_at_ms,
            updated_at_ms: self.updated_at_ms,
        })
    }
}

const JOB_COLUMNS: &str = "id, version_id, host_id, kind, state, generation, attempt, detail, \
                           retry_at_ms, updated_at_ms";

/// What one [`Mirrors::step`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepReport {
    /// Jobs the reconciler queued.
    pub queued: u64,
    /// Open jobs the reconciler cancelled: the file was deleted, or the
    /// policy no longer asks for them.
    pub obsolete: u64,
    pub done: u64,
    pub blocked: u64,
    /// Runs stopped because their job lost its claim or became stale.
    pub stopped: u64,
}

impl StepReport {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The mirror jobs of one pool.
#[derive(Debug)]
pub struct Mirrors {
    writer: SqlitePool,
    reader: SqlitePool,
    pool: Arc<Pool>,
    wake: Notify,
    /// Held for a whole step: a job replaced by another of its version and
    /// host has ended before that one runs.
    stepping: Mutex<()>,
}

impl Mirrors {
    /// Opens the jobs of `pool`'s store. Jobs a previous run left running
    /// are queued again: their attempt is cleaned up when they next run.
    pub async fn open(store: &MetadataStore, pool: Arc<Pool>) -> Result<Self, MirrorError> {
        let mirrors = Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
            pool,
            wake: Notify::new(),
            stepping: Mutex::new(()),
        };
        let now = now_ms()?;
        in_transaction(
            &mirrors.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query(
                    "UPDATE mirror_jobs SET state = 'queued', detail = 'interrupted; queued again', \
                     updated_at_ms = ? WHERE state = 'running'",
                )
                .bind(now)
                .execute(&mut *conn)
                .await?;
                Ok::<_, MirrorError>(())
            },
        )
        .await?;
        Ok(mirrors)
    }

    /// Wakes the worker: a policy or content change may need mirroring.
    pub fn nudge(&self) {
        self.wake.notify_one();
    }

    /// Waits for a nudge, or `tick` at most.
    pub async fn wait(&self, tick: Duration) {
        let _ = tokio::time::timeout(tick, self.wake.notified()).await;
    }

    /// Files mirrored at once.
    pub async fn workers(&self) -> Result<u32, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| workers_in(conn).await,
        )
        .await
    }

    pub async fn set_workers(&self, workers: u32) -> Result<(), MirrorError> {
        if !WORKERS.contains(&workers) {
            return Err(MirrorError::InvalidWorkers);
        }
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query("UPDATE mirror_settings SET workers = ? WHERE singleton = 1")
                    .bind(i64::from(workers))
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, MirrorError>(())
            },
        )
        .await
    }

    /// One worker step at `now_ms`: reconcile, then run the jobs that are
    /// claimable now (at most [`STEP_JOBS`]), [`Mirrors::workers`] at once.
    /// Each runs once per step, so a job that keeps failing waits for its
    /// retry time. Steps never overlap.
    pub async fn step(&self, now_ms: i64) -> Result<StepReport, MirrorError> {
        let _step = self.stepping.lock().await;
        let mut report = self.reconcile(now_ms).await?;
        let workers = usize::try_from(self.workers().await?).unwrap_or(1);
        let ids: Vec<i64> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok::<_, MirrorError>(
                    sqlx::query_scalar(
                        "SELECT id FROM mirror_jobs WHERE state = 'queued' \
                         OR (state = 'blocked' AND retry_at_ms <= ?) ORDER BY id LIMIT ?",
                    )
                    .bind(now_ms)
                    .bind(STEP_JOBS)
                    .fetch_all(&mut *conn)
                    .await?,
                )
            },
        )
        .await?;
        let outcomes: Vec<Result<Option<JobState>, MirrorError>> = stream::iter(ids)
            .map(|id| async move {
                let Some(job) = self.claim(id, now_ms).await? else {
                    return Ok(None);
                };
                let claim = MirrorClaim {
                    job: job.id,
                    attempt: job.attempt,
                };
                let (pool, version, host) = (&self.pool, job.version, job.host);
                let outcome = match job.kind {
                    JobKind::Copy => pool.mirror(version, host, claim).await,
                    JobKind::Repair => pool.repair(version, host, claim).await,
                    JobKind::Remove => pool.retire(version, host, claim).await,
                    JobKind::Move => pool.relocate(version, host, claim).await,
                };
                self.finish(&job, outcome, now_ms).await
            })
            .buffer_unordered(workers)
            .collect()
            .await;
        for outcome in outcomes {
            match outcome? {
                Some(JobState::Done) => report.done += 1,
                Some(JobState::Blocked) => report.blocked += 1,
                Some(JobState::Cancelled) => report.stopped += 1,
                _ => {}
            }
        }
        Ok(report)
    }

    /// Queues a job for every committed version of a live file whose
    /// targets include a host without a complete copy, and cancels open
    /// jobs whose file was deleted or whose host is no longer a target, or
    /// for a removal is one again. Metadata only, in bounded batches that
    /// only read, unless they find something to do.
    // shortcut: every pass scans every committed version (about a
    // second for 100,000 files); track changed subtrees instead if passes
    // over larger pools take too long.
    pub async fn reconcile(&self, now_ms: i64) -> Result<StepReport, MirrorError> {
        let mut report = StepReport {
            obsolete: self.cancel_obsolete(now_ms).await?,
            ..StepReport::default()
        };
        // A choice changed during the pass is seen by the next one.
        let mut targets = namespace::Targets::default();
        let mut after = 0i64;
        loop {
            let (lacking, last) = in_transaction(
                &self.reader,
                BEGIN_READ,
                async |conn: &mut SqliteConnection| lacking_after(conn, after, &mut targets).await,
            )
            .await?;
            if !lacking.is_empty() {
                report.queued += in_transaction(
                    &self.writer,
                    BEGIN_WRITE,
                    async |conn: &mut SqliteConnection| queue_copies(conn, &lacking, now_ms).await,
                )
                .await?;
            }
            match last {
                Some(last) => after = last,
                None => break,
            }
        }
        report.queued += self.queue_moves(now_ms).await?;
        Ok(report)
    }

    async fn cancel_obsolete(&self, now_ms: i64) -> Result<u64, MirrorError> {
        let found = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| obsolete_jobs(conn, None).await,
        )
        .await?;
        let mut cancelled = 0;
        for batch in found.chunks(SCAN_BATCH as usize) {
            cancelled += in_transaction(
                &self.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| {
                    // The policy may have changed since.
                    let still = obsolete_jobs(conn, Some(batch)).await?;
                    let mut by_reason: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
                    for &(id, reason) in &still {
                        by_reason.entry(reason).or_default().push(id);
                    }
                    for (reason, ids) in by_reason {
                        sqlx::query(
                            "UPDATE mirror_jobs SET state = 'cancelled', detail = ?, \
                             retry_at_ms = NULL, updated_at_ms = ? \
                             WHERE id IN (SELECT value FROM json_each(?))",
                        )
                        .bind(reason)
                        .bind(now_ms)
                        .bind(id_list(ids))
                        .execute(&mut *conn)
                        .await?;
                    }
                    Ok::<_, MirrorError>(still.len() as u64)
                },
            )
            .await?;
        }
        Ok(cancelled)
    }

    /// Claims job `id` for its next attempt if it is queued, or blocked
    /// with its retry time come.
    async fn claim(&self, id: i64, now_ms: i64) -> Result<Option<Job>, MirrorError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                // Above every attempt any job made on this version and host.
                let claimed = sqlx::query(
                    "UPDATE mirror_jobs SET state = 'running', retry_at_ms = NULL, \
                     updated_at_ms = ?1, attempt = 1 + MAX(attempt, \
                       (SELECT COALESCE(MAX(s.attempt), 0) FROM shard_objects s \
                        WHERE s.version_id = mirror_jobs.version_id \
                          AND s.host_id = mirror_jobs.host_id)) \
                     WHERE id = ?2 AND (state = 'queued' \
                       OR (state = 'blocked' AND retry_at_ms <= ?1))",
                )
                .bind(now_ms)
                .bind(id)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                if claimed == 0 {
                    return Ok(None);
                }
                job_in(conn, id).await.map(Some)
            },
        )
        .await
    }

    /// Records how a run ended, unless the job changed meanwhile (the owner
    /// cancelled it). Returns the state it recorded.
    async fn finish(
        &self,
        job: &Job,
        outcome: Result<MirrorOutcome, PoolError>,
        now_ms: i64,
    ) -> Result<Option<JobState>, MirrorError> {
        let (state, detail, retry) = match outcome {
            Ok(MirrorOutcome::Complete) => (JobState::Done, String::new(), None),
            Ok(MirrorOutcome::Unchecked(reason)) => (JobState::Done, reason, None),
            Ok(MirrorOutcome::Blocked(reason)) => {
                (JobState::Blocked, reason, Some(now_ms + RETRY_AFTER_MS))
            }
            Ok(MirrorOutcome::Stale(reason)) => (JobState::Cancelled, reason, None),
            Err(e) => (
                JobState::Blocked,
                e.to_string(),
                Some(now_ms + RETRY_AFTER_MS),
            ),
        };
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let current: Option<(String, i64)> =
                    sqlx::query_as("SELECT state, attempt FROM mirror_jobs WHERE id = ?")
                        .bind(job.id)
                        .fetch_optional(&mut *conn)
                        .await?;
                if current != Some(("running".into(), i64::from(job.attempt))) {
                    return Ok::<_, MirrorError>(None);
                }
                set_state(conn, job.id, state, &detail, retry, now_ms).await?;
                Ok(Some(state))
            },
        )
        .await
    }

    /// Cancels a queued, blocked, or running job. A running one stops at its
    /// next effect and deletes what its attempt uploaded; a removal keeps
    /// what it has not deleted, and the host stays excluded.
    pub async fn cancel(&self, id: i64) -> Result<(), MirrorError> {
        let now = now_ms()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let job = job_in(conn, id).await?;
                if !matches!(
                    job.state,
                    JobState::Queued | JobState::Blocked | JobState::Running
                ) {
                    return Err(MirrorError::WrongState {
                        id,
                        state: job.state.as_str().into(),
                        allowed: "queued, blocked, or running",
                        action: "cancelled",
                    });
                }
                set_state(
                    conn,
                    id,
                    JobState::Cancelled,
                    "cancelled by the owner",
                    None,
                    now,
                )
                .await
            },
        )
        .await
    }

    /// Queues a blocked or cancelled job again at the current policy
    /// generation, unless another open job for its version and host exists.
    pub async fn retry(&self, id: i64) -> Result<(), MirrorError> {
        let now = now_ms()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let job = job_in(conn, id).await?;
                if !matches!(job.state, JobState::Blocked | JobState::Cancelled) {
                    return Err(MirrorError::WrongState {
                        id,
                        state: job.state.as_str().into(),
                        allowed: "blocked or cancelled",
                        action: "retried",
                    });
                }
                let open: Option<i64> = sqlx::query_scalar(
                    "SELECT id FROM mirror_jobs WHERE version_id = ? AND host_id = ? \
                     AND state IN ('queued', 'running', 'blocked') AND id <> ?",
                )
                .bind(job.version.get())
                .bind(job.host.get())
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
                if open.is_some() {
                    return Ok(());
                }
                sqlx::query(
                    "UPDATE mirror_jobs SET state = 'queued', detail = 'retried by the owner', \
                     retry_at_ms = NULL, updated_at_ms = ?, \
                     generation = (SELECT generation FROM mirror_settings) WHERE id = ?",
                )
                .bind(now)
                .bind(id)
                .execute(&mut *conn)
                .await?;
                Ok(())
            },
        )
        .await?;
        self.nudge();
        Ok(())
    }

    /// The most recent `limit` jobs, newest first.
    pub async fn jobs(&self, limit: u32) -> Result<Vec<Job>, MirrorError> {
        self.jobs_page(None, None, limit).await
    }

    /// At most `limit` jobs, newest first: those in `state`, or all, with
    /// an id below `before`.
    pub async fn jobs_page(
        &self,
        state: Option<JobState>,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Job>, MirrorError> {
        let filter = if state.is_some() {
            "state = ?1"
        } else {
            "?1 IS NULL"
        };
        let sql = format!(
            "SELECT {JOB_COLUMNS} FROM mirror_jobs WHERE {filter} AND id < ?2 \
             ORDER BY id DESC LIMIT ?3"
        );
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let rows: Vec<JobRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(state.map(JobState::as_str))
                    .bind(before.unwrap_or(i64::MAX))
                    .bind(i64::from(limit))
                    .fetch_all(&mut *conn)
                    .await?;
                rows.into_iter().map(JobRow::into_job).collect()
            },
        )
        .await
    }
}

/// The queued and blocked jobs that nothing wants any more, and why: all of
/// them, or those among `among`.
async fn obsolete_jobs(
    conn: &mut SqliteConnection,
    among: Option<&[(i64, &'static str)]>,
) -> Result<Vec<(i64, &'static str)>, MirrorError> {
    let jobs = match among {
        None => "mirror_jobs j",
        Some(_) => "json_each(?1) one CROSS JOIN mirror_jobs j ON j.id = one.value",
    };
    let sql = format!(
        "SELECT j.id, j.host_id, v.node_id, j.kind, n.deleted_at_ms IS NOT NULL FROM {jobs} \
         CROSS JOIN file_versions v ON v.id = j.version_id CROSS JOIN nodes n ON n.id = v.node_id \
         WHERE j.state IN ('queued', 'blocked') AND ?1 = ?1"
    );
    let open: Vec<(i64, i64, i64, String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id_list(among.unwrap_or_default().iter().map(|job| job.0)))
        .fetch_all(&mut *conn)
        .await?;
    if open.is_empty() {
        return Ok(Vec::new());
    }
    let leaving: Vec<i64> = sqlx::query_scalar(
        "SELECT a.host_id FROM account_leaving l \
         JOIN accounts a ON a.id = l.account_id WHERE l.paused = 0",
    )
    .fetch_all(&mut *conn)
    .await?;
    let targets = namespace::Targets::default()
        .of(conn, open.iter().map(|job| job.2))
        .await?;
    let mut out = Vec::new();
    for (id, host, node, kind, deleted) in open {
        let target = targets
            .get(&node)
            .is_some_and(|t| t.contains(&HostId::new(host)));
        let reason = match (JobKind::parse(&kind)?, target) {
            _ if deleted => "the file was deleted",
            (JobKind::Copy | JobKind::Repair | JobKind::Move, false) => {
                "the host is no longer a target of the file"
            }
            (JobKind::Remove, true) => "the host is a target of the file again",
            (JobKind::Move, true) if !leaving.contains(&host) => {
                "no account of the host is being emptied"
            }
            _ => continue,
        };
        out.push((id, reason));
    }
    Ok(out)
}

/// The versions of live files, among the next [`SCAN_BATCH`] after `after`,
/// that lack a complete copy on a target and have no job that settles it,
/// and the last version looked at (`None`: there was none).
async fn lacking_after(
    conn: &mut SqliteConnection,
    after: i64,
    targets: &mut namespace::Targets,
) -> Result<(Vec<i64>, Option<i64>), MirrorError> {
    let versions: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT v.id, v.node_id FROM file_versions v JOIN nodes n ON n.id = v.node_id \
         JOIN version_content c ON c.version_id = v.id \
         WHERE v.state = 'committed' AND n.deleted_at_ms IS NULL AND v.id > ? \
         ORDER BY v.id LIMIT ?",
    )
    .bind(after)
    .bind(SCAN_BATCH)
    .fetch_all(&mut *conn)
    .await?;
    let Some(&(last, _)) = versions.last() else {
        return Ok((Vec::new(), None));
    };
    let settled: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT s.version_id, s.host_id FROM json_each(?1) j \
         CROSS JOIN version_content c ON c.version_id = j.value \
         CROSS JOIN shard_objects s ON s.version_id = j.value \
         WHERE s.state = 'stored' AND s.retiring = 0 GROUP BY s.version_id, s.host_id \
         HAVING COUNT(*) = c.stripe_count * (c.data_shards + c.parity_shards) \
         UNION ALL \
         SELECT m.version_id, m.host_id FROM json_each(?1) j \
         CROSS JOIN mirror_jobs m ON m.version_id = j.value \
         WHERE m.state IN ('queued', 'running', 'blocked') \
            OR (m.kind IN ('copy', 'repair') AND m.state = 'cancelled' \
                AND m.generation = (SELECT generation FROM mirror_settings))",
    )
    .bind(id_list(versions.iter().map(|v| v.0)))
    .fetch_all(&mut *conn)
    .await?;
    let settled: HashSet<(i64, i64)> = settled.into_iter().collect();
    let targets = targets.of(conn, versions.iter().map(|v| v.1)).await?;
    let lacking = versions
        .into_iter()
        .filter(|(version, node)| {
            targets
                .get(node)
                .is_some_and(|t| t.iter().any(|h| !settled.contains(&(*version, h.get()))))
        })
        .map(|(version, _)| version)
        .collect();
    Ok((lacking, Some(last)))
}

/// Queues a copy for every target of `versions` that lacks one, as far as
/// that still holds.
async fn queue_copies(
    conn: &mut SqliteConnection,
    versions: &[i64],
    now_ms: i64,
) -> Result<u64, MirrorError> {
    let generation: i64 = sqlx::query_scalar("SELECT generation FROM mirror_settings")
        .fetch_one(&mut *conn)
        .await?;
    let live: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT v.id, v.node_id, c.stripe_count * (c.data_shards + c.parity_shards) \
         FROM json_each(?) j CROSS JOIN file_versions v ON v.id = j.value \
         JOIN nodes n ON n.id = v.node_id JOIN version_content c ON c.version_id = v.id \
         WHERE v.state = 'committed' AND n.deleted_at_ms IS NULL",
    )
    .bind(id_list(versions.iter().copied()))
    .fetch_all(&mut *conn)
    .await?;
    let mut queued = 0;
    for (version, node, expected) in live {
        let complete: Vec<i64> = sqlx::query_scalar(
            "SELECT host_id FROM shard_objects WHERE version_id = ? AND state = 'stored' \
             AND retiring = 0 GROUP BY host_id HAVING COUNT(*) = ?",
        )
        .bind(version)
        .bind(expected)
        .fetch_all(&mut *conn)
        .await?;
        for host in namespace::effective_targets(conn, node).await? {
            if complete.contains(&host.get()) {
                continue;
            }
            // Not again at the generation the owner cancelled it at.
            let inserted = sqlx::query(
                "INSERT OR IGNORE INTO mirror_jobs (version_id, host_id, state, generation, \
                 created_at_ms, updated_at_ms) \
                 SELECT ?1, ?2, 'queued', ?3, ?4, ?4 WHERE NOT EXISTS ( \
                     SELECT 1 FROM mirror_jobs WHERE version_id = ?1 AND host_id = ?2 \
                     AND kind IN ('copy', 'repair') AND state = 'cancelled' AND generation = ?3)",
            )
            .bind(version)
            .bind(host.get())
            .bind(generation)
            .bind(now_ms)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            queued += inserted;
        }
    }
    Ok(queued)
}

fn count(n: i64) -> Result<u64, MirrorError> {
    u64::try_from(n).map_err(|_| MirrorError::Corrupt(format!("count {n}")))
}

async fn job_in(conn: &mut SqliteConnection, id: i64) -> Result<Job, MirrorError> {
    let sql = format!("SELECT {JOB_COLUMNS} FROM mirror_jobs WHERE id = ?");
    let row: Option<JobRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    row.ok_or(MirrorError::JobNotFound(id))?.into_job()
}

async fn set_state(
    conn: &mut SqliteConnection,
    id: i64,
    state: JobState,
    detail: &str,
    retry_at_ms: Option<i64>,
    now_ms: i64,
) -> Result<(), MirrorError> {
    sqlx::query(
        "UPDATE mirror_jobs SET state = ?, detail = ?, retry_at_ms = ?, updated_at_ms = ? \
         WHERE id = ?",
    )
    .bind(state.as_str())
    .bind(detail)
    .bind(retry_at_ms)
    .bind(now_ms)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn workers_in(conn: &mut SqliteConnection) -> Result<u32, MirrorError> {
    let workers: i64 = sqlx::query_scalar("SELECT workers FROM mirror_settings")
        .fetch_one(&mut *conn)
        .await?;
    u32::try_from(workers).map_err(|_| MirrorError::Corrupt(format!("workers {workers}")))
}

fn now_ms() -> Result<i64, MirrorError> {
    crate::clock::unix_now_ms().ok_or_else(|| MirrorError::Corrupt("system clock".into()))
}
