//! Reclaiming space (M6-6, ADR 0014 section 7): the objects of files
//! deleted longer ago than the grace period, objects whose delete was begun
//! but never confirmed, and orphans of this pool.
//!
//! The queue is the shard rows themselves. A row is marked `retiring` in a
//! transaction that checks the tombstone and its age again; only then is its
//! object deleted, and only a confirmed delete makes the row `absent`. So a
//! crash loses nothing, and what is on an account that is out stays queued.
//!
//! After a restore nothing is reclaimed until the owner allows it: the
//! restored metadata may be older than the objects it is compared with.

use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use sqlx::SqliteConnection;

use super::mirror::mark_retiring;
use super::rows::{self, LiveShard};
use super::{Pool, PoolError};
use crate::hosts::{AccountId, BackendError, HostId, ObjectName};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace::FileVersionId;
use crate::storage::format::PoolId;

const DAY_MS: i64 = 24 * 3600 * 1000;
/// Copies (one version on one host) one step deletes at most.
const STEP_COPIES: i64 = 200;
/// How long a step waits for reads of a deleted file; longer ones are left
/// for a later step.
const PIN_WAIT: Duration = Duration::from_millis(100);
/// An account is searched for orphans this often.
const SWEEP_EVERY_MS: i64 = DAY_MS;
const PAGE: usize = 1000;
/// Orphans one step deletes at most.
const STEP_ORPHANS: i64 = 1000;

/// Days between a deletion and the delete of its objects
/// (`upkeep_settings.grace_days`).
pub const GRACE_DAYS: std::ops::RangeInclusive<u32> = 1..=365;

/// What one [`Pool::reclaim`] step did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReclaimReport {
    /// Nothing was done: the owner has not allowed it since a restore.
    pub held: bool,
    /// Objects of deleted files, of unfinished deletes, and of stopped
    /// uploads now gone.
    pub deleted: u64,
    /// Objects that could not be deleted now; they stay queued.
    pub pending: u64,
    /// Orphans found for the first time, and deleted ones.
    pub orphans_found: u64,
    pub orphans_deleted: u64,
}

#[derive(Debug, Default)]
pub(super) struct ReclaimState {
    /// The last copy handled; the next step goes on after it.
    after: (i64, i64),
    /// When each account was last searched for orphans in this run.
    swept: BTreeMap<i64, i64>,
}

impl Pool {
    /// One step at `now_ms`. The caller makes sure that no mirror job runs
    /// meanwhile: one could store a shard again under the name being
    /// deleted.
    pub(crate) async fn reclaim(&self, now_ms: i64) -> Result<ReclaimReport, PoolError> {
        if self.reclamation_held().await? {
            return Ok(ReclaimReport {
                held: true,
                ..ReclaimReport::default()
            });
        }
        let away = self.unreadable_accounts().await?;
        let mut report = ReclaimReport::default();
        self.reclaim_shards(now_ms, &away, &mut report).await?;
        self.find_orphans(now_ms, &mut report).await?;
        self.delete_orphans(now_ms, &away, &mut report).await?;
        Ok(report)
    }

    /// Whether reclamation waits for the owner's word after a restore.
    pub(crate) async fn reclamation_held(&self) -> Result<bool, PoolError> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE((SELECT MAX(id) FROM restores), 0) > reclaim_after_restore \
             FROM upkeep_settings",
        )
        .fetch_one(&self.reader)
        .await?)
    }

    fn reclaim_state(&self) -> std::sync::MutexGuard<'_, ReclaimState> {
        // Only hints: a lost one repeats work.
        self.reclaim.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn reclaim_shards(
        &self,
        now_ms: i64,
        away: &str,
        report: &mut ReclaimReport,
    ) -> Result<(), PoolError> {
        let after = self.reclaim_state().after;
        let copies: Vec<(i64, i64)> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let before = deleted_before(conn, now_ms).await?;
                // A job of the copy that is still open does its own deletes.
                Ok::<_, PoolError>(
                    sqlx::query_as(
                        "SELECT s.version_id, s.host_id \
                         FROM nodes n JOIN file_versions v ON v.node_id = n.id \
                         JOIN shard_objects s ON s.version_id = v.id \
                         WHERE n.deleted_at_ms <= ?1 AND v.state = 'committed' \
                           AND s.state <> 'absent' \
                           AND s.account_id NOT IN (SELECT value FROM json_each(?2)) \
                           AND (s.version_id, s.host_id) > (?3, ?4) \
                         UNION \
                         SELECT s.version_id, s.host_id FROM shard_objects s \
                         JOIN file_versions v ON v.id = s.version_id \
                         WHERE s.retiring = 1 AND s.state <> 'absent' AND v.state = 'committed' \
                           AND s.account_id NOT IN (SELECT value FROM json_each(?2)) \
                           AND (s.version_id, s.host_id) > (?3, ?4) \
                           AND NOT EXISTS (SELECT 1 FROM mirror_jobs j \
                               WHERE j.version_id = s.version_id AND j.host_id = s.host_id \
                                 AND j.state IN ('queued', 'running', 'blocked')) \
                         UNION \
                         SELECT s.version_id, s.host_id FROM shard_objects s \
                         JOIN file_versions v ON v.id = s.version_id \
                         WHERE s.state = 'planned' AND s.retiring = 0 AND v.state = 'committed' \
                           AND s.account_id NOT IN (SELECT value FROM json_each(?2)) \
                           AND (s.version_id, s.host_id) > (?3, ?4) \
                           AND NOT EXISTS (SELECT 1 FROM mirror_jobs j \
                               WHERE j.version_id = s.version_id AND j.host_id = s.host_id \
                                 AND j.state IN ('queued', 'running', 'blocked')) \
                         ORDER BY 1, 2 LIMIT ?5",
                    )
                    .bind(before)
                    .bind(away)
                    .bind(after.0)
                    .bind(after.1)
                    .bind(STEP_COPIES)
                    .fetch_all(&mut *conn)
                    .await?,
                )
            },
        )
        .await?;
        // Round and round, so that copies that cannot be deleted now do not
        // hold up the others.
        self.reclaim_state().after = copies.last().copied().unwrap_or_default();
        for (version, host) in copies {
            let (version, host) = (FileVersionId::new(version), HostId::new(host));
            let retiring = self.retire_deleted(version, host, now_ms).await?;
            // After the marking: a later read finds nothing to choose.
            if !self.pins.drained(version, PIN_WAIT).await {
                report.pending += retiring.len() as u64;
                continue;
            }
            let all = retiring.len();
            let failed = self.delete_shards(version, host, retiring).await?.len();
            report.deleted += (all - failed) as u64;
            report.pending += failed as u64;
        }
        Ok(())
    }

    /// Marks the shards of `version` on `host` as retiring if its file is
    /// still deleted and its grace has passed, and returns every shard there
    /// whose delete is due and can be tried now.
    async fn retire_deleted(
        &self,
        version: FileVersionId,
        host: HostId,
        now_ms: i64,
    ) -> Result<Vec<LiveShard>, PoolError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let before = deleted_before(conn, now_ms).await?;
                let due: Option<i64> = sqlx::query_scalar(
                    "SELECT 1 FROM file_versions v JOIN nodes n ON n.id = v.node_id \
                     WHERE v.id = ? AND v.state = 'committed' AND n.deleted_at_ms <= ?",
                )
                .bind(version.get())
                .bind(before)
                .fetch_optional(&mut *conn)
                .await?;
                let mut out = Vec::new();
                for row in rows::live_on_host(conn, version, host).await? {
                    if due.is_some() && !row.retiring {
                        mark_retiring(conn, version, host, &row).await?;
                    }
                    // An upload that was stopped, and that no job goes on
                    // with, never counted.
                    if (due.is_some() || !row.counts()) && self.backends.readable(row.shard.account)
                    {
                        out.push(row);
                    }
                }
                Ok(out)
            },
        )
        .await
    }

    /// Lists one account not searched for a day, and records the objects of
    /// this pool that no row names. What a listing lacks proves nothing.
    async fn find_orphans(&self, now_ms: i64, report: &mut ReclaimReport) -> Result<(), PoolError> {
        let accounts: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE lifecycle NOT IN ('declared_lost', 'removed') \
             ORDER BY id",
        )
        .fetch_all(&self.reader)
        .await?;
        let next = {
            let state = self.reclaim_state();
            accounts
                .into_iter()
                .filter(|&id| self.backends.readable(AccountId::new(id)))
                .map(|id| (state.swept.get(&id).copied(), id))
                .filter(|(at, _)| at.is_none_or(|at| now_ms.saturating_sub(at) >= SWEEP_EVERY_MS))
                .min()
        };
        let Some((_, id)) = next else {
            return Ok(());
        };
        self.reclaim_state().swept.insert(id, now_ms);
        let Some(backend) = self.backends.get(AccountId::new(id)) else {
            return Ok(());
        };
        let prefix = owned_prefix(self.pool_id);
        let mut cursor = None;
        loop {
            // A listing that fails ends the search; what it showed stands.
            let Ok(page) = backend.list(&prefix, cursor.as_ref(), PAGE).await else {
                return Ok(());
            };
            let owned: Vec<&str> = page
                .objects
                .iter()
                .map(|o| o.name.as_str())
                .filter(|name| is_shard_name(name, &prefix))
                .collect();
            if !owned.is_empty() {
                // Rows are written before uploads: an object that was listed
                // has its row by now, if it is to have one.
                report.orphans_found += in_transaction(
                    &self.writer,
                    BEGIN_WRITE,
                    async |conn: &mut SqliteConnection| {
                        let mut found = 0;
                        for name in &owned {
                            found += sqlx::query(
                                "INSERT OR IGNORE INTO orphan_objects \
                                 (account_id, object_name, first_seen_ms) \
                                 SELECT ?1, ?2, ?3 WHERE NOT EXISTS ( \
                                     SELECT 1 FROM shard_objects WHERE account_id = ?1 \
                                     AND object_name = ?2 AND state <> 'absent')",
                            )
                            .bind(id)
                            .bind(name)
                            .bind(now_ms)
                            .execute(&mut *conn)
                            .await?
                            .rows_affected();
                        }
                        Ok::<_, PoolError>(found)
                    },
                )
                .await?;
            }
            match page.next {
                Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
                _ => return Ok(()),
            }
        }
    }

    /// Deletes the orphans found longer ago than the grace period that no
    /// row names even now.
    async fn delete_orphans(
        &self,
        now_ms: i64,
        away: &str,
        report: &mut ReclaimReport,
    ) -> Result<(), PoolError> {
        let due: Vec<(i64, String)> = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query(
                    "DELETE FROM orphan_objects AS o WHERE EXISTS ( \
                         SELECT 1 FROM shard_objects s WHERE s.account_id = o.account_id \
                         AND s.object_name = o.object_name AND s.state <> 'absent')",
                )
                .execute(&mut *conn)
                .await?;
                let before = deleted_before(conn, now_ms).await?;
                Ok::<_, PoolError>(
                    sqlx::query_as(
                        "SELECT account_id, object_name FROM orphan_objects \
                         WHERE first_seen_ms <= ? \
                           AND account_id NOT IN (SELECT value FROM json_each(?)) \
                         ORDER BY random() LIMIT ?",
                    )
                    .bind(before)
                    .bind(away)
                    .bind(STEP_ORPHANS)
                    .fetch_all(&mut *conn)
                    .await?,
                )
            },
        )
        .await?;
        let gone: Vec<Option<(i64, String)>> = stream::iter(due)
            .map(|(id, name)| async move {
                let backend = self.backends.get(AccountId::new(id))?;
                let object = ObjectName::new(name.as_str()).ok()?;
                match backend.delete(&object).await {
                    Ok(()) | Err(BackendError::NotFound) => Some((id, name)),
                    Err(_) => None,
                }
            })
            .buffer_unordered(self.options.parallel_transfers)
            .collect()
            .await;
        let gone: Vec<(i64, String)> = gone.into_iter().flatten().collect();
        if gone.is_empty() {
            return Ok(());
        }
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                for (id, name) in &gone {
                    sqlx::query(
                        "DELETE FROM orphan_objects WHERE account_id = ? AND object_name = ?",
                    )
                    .bind(id)
                    .bind(name)
                    .execute(&mut *conn)
                    .await?;
                }
                Ok::<_, PoolError>(())
            },
        )
        .await?;
        report.orphans_deleted += gone.len() as u64;
        Ok(())
    }
}

/// What was deleted or found at or before this time is past its grace.
async fn deleted_before(conn: &mut SqliteConnection, now_ms: i64) -> Result<i64, PoolError> {
    let days: i64 = sqlx::query_scalar("SELECT grace_days FROM upkeep_settings")
        .fetch_one(&mut *conn)
        .await?;
    Ok(now_ms.saturating_sub(days * DAY_MS))
}

/// How every shard object of the pool starts ([`rows::object_name`]).
fn owned_prefix(pool: PoolId) -> String {
    format!("cp-{}-v", pool.to_hex())
}

/// Whether `name` is exactly a shard name of the pool: the prefix, then
/// `<version>-<salt>-s<stripe>-i<index>`. Anything else is not ours.
fn is_shard_name(name: &str, prefix: &str) -> bool {
    let number = |s: &str| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit());
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    let [version, salt, stripe, index] = parts[..] else {
        return false;
    };
    number(version)
        && salt.len() == 8
        && salt.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && stripe.strip_prefix('s').is_some_and(number)
        && index
            .strip_prefix('i')
            .is_some_and(|i| matches!(i, "0" | "1" | "2" | "3" | "4"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_shard_names_of_this_pool_are_owned() {
        let prefix = owned_prefix(PoolId::from_bytes([1; 16]));
        let good = format!("{prefix}7-02020202-s0-i4");
        assert!(is_shard_name(&good, &prefix));
        let other = owned_prefix(PoolId::from_bytes([2; 16]));
        assert!(!is_shard_name(&good, &other));
        for bad in [
            "7-02020202-s0-i5",
            "7-02020202-s0-i4-x",
            "7-02020202-s0",
            "7-0202020-s0-i4",
            "7-0202020G-s0-i4",
            "-02020202-s0-i4",
            "7-02020202-0-i4",
            "7-02020202-s-i4",
            "7-02020202-s0-i4.tmp",
        ] {
            assert!(!is_shard_name(&format!("{prefix}{bad}"), &prefix), "{bad}");
        }
        assert!(!is_shard_name("holiday.jpg", &prefix));
        assert!(!is_shard_name(&format!("x{good}"), &prefix));
    }
}
