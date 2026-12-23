//! Background verification and the repairs it asks for (M6-4, ADR 0014
//! section 5). Damage is recorded first; a repair is queued from that
//! record, so a crash in between loses nothing.

use sqlx::SqliteConnection;

use super::{MirrorError, Mirrors};
use crate::hosts::HostId;
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace;
use crate::storage::pool::{SCRUB_DAYS, ScrubReport};

/// Copies one step queues repairs for at most.
const STEP_REPAIRS: i64 = 500;
/// A copy with damage left after a job waits this long for the next repair:
/// each reads the whole copy.
const REPAIR_AGAIN_MS: i64 = 24 * 3600 * 1000;

impl Mirrors {
    /// Verifies the shards due at `now_ms`, then queues a repair for every
    /// damaged copy. Returns what was found and how many repairs were queued.
    pub async fn scrub(&self, now_ms: i64) -> Result<(ScrubReport, u64), MirrorError> {
        let report = self.pool.scrub(now_ms).await?;
        let away = self.pool.unreadable_accounts().await?;
        let queued = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| queue_repairs(conn, &away, now_ms).await,
        )
        .await?;
        if queued > 0 {
            self.nudge();
        }
        Ok((report, queued))
    }

    /// Every shard is verified about once in this many days.
    pub async fn scrub_days(&self) -> Result<u32, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let days: i64 = sqlx::query_scalar("SELECT scrub_days FROM upkeep_settings")
                    .fetch_one(&mut *conn)
                    .await?;
                u32::try_from(days).map_err(|_| MirrorError::Corrupt(format!("scrub days {days}")))
            },
        )
        .await
    }

    pub async fn set_scrub_days(&self, days: u32) -> Result<(), MirrorError> {
        if !SCRUB_DAYS.contains(&days) {
            return Err(MirrorError::InvalidScrubDays);
        }
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query("UPDATE upkeep_settings SET scrub_days = ?")
                    .bind(i64::from(days))
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, MirrorError>(())
            },
        )
        .await
    }
}

/// Queues a repair of every damaged copy its file still wants. Not while the
/// damaged shard's account is `away` (the repair could not check it), while
/// another job of the copy is open, after the owner cancelled one at this
/// policy generation, or soon after the last one (which may be recorded as a
/// copy: a repair that has checked everything turns into one).
async fn queue_repairs(
    conn: &mut SqliteConnection,
    away: &str,
    now_ms: i64,
) -> Result<u64, MirrorError> {
    let damaged: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT DISTINCT s.version_id, s.host_id, v.node_id FROM shard_objects s \
         JOIN file_versions v ON v.id = s.version_id JOIN nodes n ON n.id = v.node_id \
         WHERE s.damage IS NOT NULL AND s.state = 'stored' AND s.retiring = 0 \
           AND v.state = 'committed' AND n.deleted_at_ms IS NULL \
           AND s.account_id NOT IN (SELECT value FROM json_each(?1)) \
           AND NOT EXISTS (SELECT 1 FROM mirror_jobs j \
               WHERE j.version_id = s.version_id AND j.host_id = s.host_id \
                 AND (j.state IN ('queued', 'running', 'blocked') \
                   OR (j.kind IN ('copy', 'repair') AND j.updated_at_ms > ?2) \
                   OR (j.kind IN ('copy', 'repair') AND j.state = 'cancelled' \
                     AND j.generation = (SELECT generation FROM mirror_settings)))) \
         LIMIT ?3",
    )
    .bind(away)
    .bind(now_ms - REPAIR_AGAIN_MS)
    .bind(STEP_REPAIRS)
    .fetch_all(&mut *conn)
    .await?;
    let mut queued = 0;
    for (version, host, node) in damaged {
        if !namespace::effective_targets(conn, node)
            .await?
            .contains(&HostId::new(host))
        {
            continue;
        }
        queued += sqlx::query(
            "INSERT OR IGNORE INTO mirror_jobs (version_id, host_id, kind, state, generation, \
             detail, created_at_ms, updated_at_ms) \
             SELECT ?1, ?2, 'repair', 'queued', generation, 'verification found damage', ?3, ?3 \
             FROM mirror_settings",
        )
        .bind(version)
        .bind(host)
        .bind(now_ms)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    Ok(queued)
}
