//! Background verification (M6-4, ADR 0014 section 5): reads stored shards
//! whole, oldest check first, and records which are intact, missing, or
//! invalid. It changes no copy; a repair job does that.
//!
//! The pace follows the pool: a step may read the share of all stored bytes
//! that its time is of the interval, so load is spread evenly and a restart
//! or a pause causes no burst. Accounts that are out are left alone, and a
//! check that could not reach an object says nothing about it.

use std::collections::HashMap;
use std::sync::{MutexGuard, PoisonError};

use futures_util::{StreamExt, stream};
use sqlx::SqliteConnection;

use super::mirror::Checked;
use super::rows::{self, LiveShard};
use super::{Pool, PoolError};
use crate::hosts::AccountId;
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace::FileVersionId;

const DAY_MS: i64 = 24 * 3600 * 1000;
const HOUR_MS: i64 = 3600 * 1000;
/// Time credited to the first step of a run.
const FIRST_STEP_MS: i64 = 60 * 1000;
/// Shards one step reads at most, and how many at once.
const STEP_SHARDS: i64 = 256;
const PARALLEL: usize = 2;
/// Days between two checks of a shard (`upkeep_settings.scrub_days`).
pub const SCRUB_DAYS: std::ops::RangeInclusive<u32> = 1..=365;

/// What one [`Pool::scrub`] step found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScrubReport {
    pub intact: u64,
    pub missing: u64,
    pub invalid: u64,
    /// Could not be checked now; nothing was recorded about them.
    pub unknown: u64,
}

#[derive(Debug, Default)]
pub(super) struct ScrubState {
    last_step_ms: Option<i64>,
    /// The pass length `credit` was counted for.
    pass_ms: i64,
    /// Bytes that may be read now, times the pass length in ms; negative
    /// after a large shard.
    credit: i128,
    /// Stored bytes, and when they were summed.
    total: Option<(i64, i64)>,
    /// Rows that could not be checked, and until when they wait.
    again: HashMap<i64, i64>,
}

struct Due {
    row: i64,
    version: FileVersionId,
    shard: LiveShard,
}

impl Pool {
    fn scrub_state(&self) -> MutexGuard<'_, ScrubState> {
        // Plain figures, usable after a panic elsewhere.
        self.scrub.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One step at `now_ms`; the caller runs one at a time.
    pub async fn scrub(&self, now_ms: i64) -> Result<ScrubReport, PoolError> {
        let away = self.unreadable_accounts().await?;
        let (known, waiting) = {
            let mut state = self.scrub_state();
            state.again.retain(|_, until| *until > now_ms);
            let waiting: Vec<String> = state.again.keys().map(i64::to_string).collect();
            let known = state
                .total
                .filter(|(at, _)| (0..HOUR_MS).contains(&now_ms.saturating_sub(*at)));
            (known, format!("[{}]", waiting.join(",")))
        };
        let (pass_ms, total, due) = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let days: i64 = sqlx::query_scalar("SELECT scrub_days FROM upkeep_settings")
                    .fetch_one(&mut *conn)
                    .await?;
                // A quarter of the interval is slack for outages and pauses.
                let pass_ms = days * DAY_MS * 3 / 4;
                let total = match known {
                    Some(total) => total,
                    None => {
                        let bytes = sqlx::query_scalar(
                            "SELECT COALESCE(SUM(object_len), 0) FROM shard_objects \
                             WHERE state = 'stored' AND retiring = 0",
                        )
                        .fetch_one(&mut *conn)
                        .await?;
                        (now_ms, bytes)
                    }
                };
                let due = due_shards(conn, now_ms - pass_ms, &away, &waiting).await?;
                Ok::<_, PoolError>((pass_ms, total, due))
            },
        )
        .await?;
        let chosen = {
            let mut state = self.scrub_state();
            state.total = Some(total);
            let elapsed = state
                .last_step_ms
                .map_or(FIRST_STEP_MS, |last| now_ms.saturating_sub(last).max(0));
            state.last_step_ms = Some(now_ms);
            if state.pass_ms != pass_ms {
                // Another interval applies at once, without the old debt.
                state.pass_ms = pass_ms;
                state.credit = 0;
            }
            let bytes = i128::from(total.1);
            // At most an hour is saved up, so a pause causes no burst.
            state.credit =
                (state.credit + bytes * i128::from(elapsed)).min(bytes * i128::from(HOUR_MS));
            let mut chosen = Vec::new();
            for shard in due {
                if state.credit <= 0 {
                    break;
                }
                state.credit -= i128::from(shard.shard.shard.len) * i128::from(pass_ms);
                chosen.push(shard);
            }
            chosen
        };
        let checks: Vec<Result<(Due, Checked), PoolError>> = stream::iter(chosen)
            .map(|due| async move {
                let checked = match self.version_keys(due.version).await? {
                    Some(keys) => self.check_shard(&keys, &due.shard).await?,
                    None => return Err(PoolError::NoContent(due.version)),
                };
                Ok((due, checked))
            })
            .buffer_unordered(PARALLEL)
            .collect()
            .await;
        let mut report = ScrubReport::default();
        let mut found = Vec::new();
        for check in checks {
            let (due, checked) = check?;
            let damage = match checked {
                Checked::Good => {
                    report.intact += 1;
                    None
                }
                Checked::Missing => {
                    report.missing += 1;
                    Some("missing")
                }
                Checked::Invalid => {
                    report.invalid += 1;
                    Some("invalid")
                }
                Checked::Unknown(_) => {
                    report.unknown += 1;
                    // Not soon: one that keeps failing must not take the
                    // turns of the others.
                    let until = now_ms + pass_ms / 4;
                    self.scrub_state().again.insert(due.row, until);
                    continue;
                }
            };
            found.push((due, damage));
        }
        if !found.is_empty() {
            in_transaction(
                &self.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| {
                    for (due, damage) in &found {
                        let host = due.shard.shard.host;
                        rows::record_check(conn, due.version, host, &due.shard, *damage, now_ms)
                            .await?;
                    }
                    Ok::<_, PoolError>(())
                },
            )
            .await?;
        }
        Ok(report)
    }

    /// The accounts whose objects cannot be read now, as a JSON array.
    pub(crate) async fn unreadable_accounts(&self) -> Result<String, PoolError> {
        let accounts: Vec<i64> = sqlx::query_scalar("SELECT id FROM accounts")
            .fetch_all(&self.reader)
            .await?;
        let away: Vec<String> = accounts
            .into_iter()
            .filter(|&id| !self.backends.readable(AccountId::new(id)))
            .map(|id| id.to_string())
            .collect();
        Ok(format!("[{}]", away.join(",")))
    }
}

/// Stored shards of live files last verified before `before_ms`, those never
/// verified first.
async fn due_shards(
    conn: &mut SqliteConnection,
    before_ms: i64,
    away: &str,
    waiting: &str,
) -> Result<Vec<Due>, PoolError> {
    let found: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT s.rowid, s.version_id, s.host_id FROM shard_objects s \
         JOIN file_versions v ON v.id = s.version_id JOIN nodes n ON n.id = v.node_id \
         WHERE s.state = 'stored' AND s.retiring = 0 AND COALESCE(s.verified_at_ms, 0) <= ?1 \
           AND v.state = 'committed' AND n.deleted_at_ms IS NULL \
           AND s.account_id NOT IN (SELECT value FROM json_each(?2)) \
           AND s.rowid NOT IN (SELECT value FROM json_each(?3)) \
         ORDER BY COALESCE(s.verified_at_ms, 0), s.rowid LIMIT ?4",
    )
    .bind(before_ms.max(0))
    .bind(away)
    .bind(waiting)
    .bind(STEP_SHARDS)
    .fetch_all(&mut *conn)
    .await?;
    let mut due = Vec::with_capacity(found.len());
    for (row, version, _) in found {
        due.push(Due {
            row,
            version: FileVersionId::new(version),
            shard: rows::live_row(conn, row).await?,
        });
    }
    Ok(due)
}
