//! Staged versions whose writer was dropped before it committed or
//! abandoned them, for example a WebDAV handler whose client went away.
//!
//! A [`StagedGuard`] names the versions a writer has staged and not yet
//! finished. Dropped while it still names some, it hands their ids to the
//! pool; [`Pool::abandon_dropped`] then abandons each that is still staged,
//! in the write transaction, and deletes its objects. Dropping is no
//! rollback: the guard only says where to look, and the state recorded in
//! the database decides. A version that was committed meanwhile stays.
//!
//! The cleanup also removes the write's staging files, which are named by
//! version.
//!
//! Not covered, until the next start ([`Pool::open`]): a writer dropped
//! while its first transaction commits, before the guard knows the
//! version; and a stripe file that the blocking encoder of a dropped write
//! creates after the cleanup ran.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sqlx::SqliteConnection;
use tokio::sync::Notify;

use super::{CleanupReport, Pool, PoolError, rows};
use crate::metadata::{BEGIN_WRITE, in_transaction};
use crate::namespace::{self, FileVersionId, VersionState};

/// Ids handed over by dropped guards.
#[derive(Debug, Default)]
pub(super) struct Dropped {
    versions: Mutex<Vec<FileVersionId>>,
    wake: Notify,
}

impl Dropped {
    fn versions(&self) -> MutexGuard<'_, Vec<FileVersionId>> {
        // Every holder makes one push, extend, or take.
        self.versions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The versions a writer has staged and not yet committed or abandoned.
/// See the module documentation.
#[must_use = "dropping the guard hands its versions to the cleanup"]
#[derive(Debug)]
pub struct StagedGuard {
    versions: Vec<FileVersionId>,
    dropped: Arc<Dropped>,
}

impl StagedGuard {
    pub(super) fn push(&mut self, version: FileVersionId) {
        self.versions.push(version);
    }

    /// Forgets `version`: it was committed or abandoned.
    pub(super) fn release(&mut self, version: FileVersionId) {
        self.versions.retain(|&v| v != version);
    }

    /// Forgets every version: each was committed or abandoned.
    pub fn disarm(mut self) {
        self.versions.clear();
    }
}

impl Drop for StagedGuard {
    fn drop(&mut self) {
        if !self.versions.is_empty() {
            self.dropped.versions().append(&mut self.versions);
            self.dropped.wake.notify_one();
        }
    }
}

impl Pool {
    /// A guard for `version`, which the caller staged and will commit or
    /// abandon. Call [`StagedGuard::disarm`] once it has.
    pub fn guard_staged(&self, version: FileVersionId) -> StagedGuard {
        let mut guard = self.empty_guard();
        guard.push(version);
        guard
    }

    pub(super) fn empty_guard(&self) -> StagedGuard {
        StagedGuard {
            versions: Vec::new(),
            dropped: Arc::clone(&self.dropped),
        }
    }

    /// Waits until a guard hands over versions. Returns at once if one did
    /// since the last call.
    pub async fn dropped_handed_over(&self) {
        self.dropped.wake.notified().await;
    }

    /// Abandons the versions that dropped guards handed over and that are
    /// still staged, and deletes the objects of each abandoned one. Objects
    /// on unreachable accounts stay for [`Pool::cleanup_abandoned`]. On a
    /// metadata error the versions not yet done are kept for the next call.
    pub async fn abandon_dropped(&self) -> Result<CleanupReport, PoolError> {
        let versions = std::mem::take(&mut *self.dropped.versions());
        let mut total = CleanupReport::default();
        for (i, &version) in versions.iter().enumerate() {
            match self.abandon_if_staged(version).await {
                Ok(report) => total += report,
                Err(e) => {
                    self.dropped.versions().extend_from_slice(&versions[i..]);
                    return Err(e);
                }
            }
        }
        Ok(total)
    }

    async fn abandon_if_staged(&self, version: FileVersionId) -> Result<CleanupReport, PoolError> {
        let abandoned = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| match namespace::file_version_in(conn, version)
                .await?
                .state
            {
                VersionState::Staged => {
                    namespace::abandon_version_in(conn, version).await?;
                    rows::settle_abandoned(conn, version).await?;
                    Ok::<_, PoolError>(true)
                }
                VersionState::Abandoned => Ok(true),
                VersionState::Committed => Ok(false),
            },
        )
        .await?;
        // Abandoned is final, so its objects are no committed file's.
        if !abandoned {
            return Ok(CleanupReport::default());
        }
        self.remove_version_staging(version).await;
        self.delete_objects(version).await
    }

    /// Removes the staging files of the dropped write of `version`. Best
    /// effort: what is left is cleared at the next open.
    async fn remove_version_staging(&self, version: FileVersionId) {
        let prefix = format!("{}-", version.get());
        let Ok(mut entries) = tokio::fs::read_dir(&self.staging).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
}
