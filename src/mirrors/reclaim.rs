//! When space is reclaimed (M6-6, ADR 0014 section 7), and the owner's
//! settings for it.

use sqlx::SqliteConnection;

use super::{MirrorError, Mirrors};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace::Actor;
use crate::storage::pool::{GRACE_DAYS, ReclaimReport};

impl Mirrors {
    /// One step of reclaiming at `now_ms`, never while mirror jobs run.
    pub async fn reclaim(&self, now_ms: i64) -> Result<ReclaimReport, MirrorError> {
        let _step = self.stepping.lock().await;
        Ok(self.pool.reclaim(now_ms).await?)
    }

    /// Whether nothing is reclaimed because a backup was restored since the
    /// owner last allowed it.
    pub async fn reclamation_held(&self) -> Result<bool, MirrorError> {
        Ok(self.pool.reclamation_held().await?)
    }

    /// The owner's word that objects the restored metadata does not know, or
    /// lists as deleted, may be deleted after their grace period.
    pub async fn allow_reclamation(&self, actor: &Actor<'_>) -> Result<(), MirrorError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                sqlx::query(
                    "UPDATE upkeep_settings SET reclaim_after_restore = \
                     (SELECT COALESCE(MAX(id), 0) FROM restores)",
                )
                .execute(&mut *conn)
                .await?;
                Ok::<_, MirrorError>(())
            },
        )
        .await
    }

    /// Days the objects of a deleted file are kept.
    pub async fn grace_days(&self) -> Result<u32, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let days: i64 = sqlx::query_scalar("SELECT grace_days FROM upkeep_settings")
                    .fetch_one(&mut *conn)
                    .await?;
                u32::try_from(days).map_err(|_| MirrorError::Corrupt(format!("grace days {days}")))
            },
        )
        .await
    }

    pub async fn set_grace_days(&self, days: u32) -> Result<(), MirrorError> {
        if !GRACE_DAYS.contains(&days) {
            return Err(MirrorError::InvalidGraceDays);
        }
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query("UPDATE upkeep_settings SET grace_days = ?")
                    .bind(i64::from(days))
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, MirrorError>(())
            },
        )
        .await
    }
}
