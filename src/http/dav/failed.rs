//! Failed uploads, remembered briefly to protect what they tried to replace.
//!
//! rclone's WebDAV backend deletes the target path after any failed or
//! cancelled upload, to clean up a partial file. This server never publishes
//! a partial upload: the version the PUT tried to replace is still the
//! committed one, and that cleanup DELETE would destroy it. After a PUT by a
//! credential fails, a DELETE of the same path by the same credential within
//! [`FAILED_UPLOAD_WINDOW`] is refused while the version the PUT tried to
//! replace is still current (owner decision M3-4, ADR 0011 section 4).
//! rclone ignores the answer to its cleanup DELETE.
//!
//! The record lives in memory only (rclone's DELETE follows within seconds;
//! a restart forgets it) and is bounded by [`MAX_FAILED_UPLOADS`]. It is
//! advisory: it never commits or rolls back anything.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::clock::WallClock;
use crate::namespace::{FileVersionId, LockHolder, Name, NamespacePath};

/// How long a failed upload protects the version it tried to replace.
pub const FAILED_UPLOAD_WINDOW: Duration = Duration::from_secs(30);
/// Failed uploads remembered at once; the oldest is forgotten first.
pub const MAX_FAILED_UPLOADS: usize = 4096;

type Key = (LockHolder, String);

#[derive(Debug, Clone, Copy)]
struct Entry {
    at_ms: i64,
    replaced: FileVersionId,
}

#[derive(Debug, Default)]
pub(crate) struct FailedUploads {
    entries: Mutex<HashMap<Key, Entry>>,
}

impl FailedUploads {
    /// The entry key of `path` for `holder`: names by their comparison key.
    pub(crate) fn key(holder: LockHolder, path: &NamespacePath) -> Key {
        let names: Vec<String> = path.components().iter().map(Name::key).collect();
        (holder, names.join("/"))
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<Key, Entry>> {
        // A panic while holding the lock leaves a consistent map: every
        // operation is a single insert or remove.
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record(&self, key: Key, replaced: FileVersionId, now_ms: i64) {
        let mut entries = self.entries();
        if entries.len() >= MAX_FAILED_UPLOADS && !entries.contains_key(&key) {
            entries.retain(|_, e| !expired(e, now_ms));
            if entries.len() >= MAX_FAILED_UPLOADS
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, e)| e.at_ms)
                    .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(
            key,
            Entry {
                at_ms: now_ms,
                replaced,
            },
        );
    }

    fn clear(&self, key: &Key) {
        self.entries().remove(key);
    }

    /// The version a recent failed upload of `key` tried to replace.
    pub(crate) fn protected(&self, key: &Key, now_ms: i64) -> Option<FileVersionId> {
        let mut entries = self.entries();
        match entries.get(key) {
            Some(entry) if !expired(entry, now_ms) => Some(entry.replaced),
            Some(_) => {
                entries.remove(key);
                None
            }
            None => None,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries().len()
    }
}

fn expired(entry: &Entry, now_ms: i64) -> bool {
    let window = i64::try_from(FAILED_UPLOAD_WINDOW.as_millis()).unwrap_or(i64::MAX);
    now_ms.saturating_sub(entry.at_ms) >= window
}

/// One PUT over an existing version. Unless [`PutAttempt::succeeded`] is
/// called, dropping it records a failed upload: an error answer, or a
/// handler dropped with its connection (a client cancelling the upload).
pub(crate) struct PutAttempt {
    uploads: Arc<FailedUploads>,
    clock: Arc<dyn WallClock>,
    key: Key,
    replaced: Option<FileVersionId>,
    done: bool,
}

impl PutAttempt {
    pub(crate) fn new(
        uploads: Arc<FailedUploads>,
        clock: Arc<dyn WallClock>,
        key: Key,
        replaced: Option<FileVersionId>,
    ) -> Self {
        Self {
            uploads,
            clock,
            key,
            replaced,
            done: false,
        }
    }

    /// The upload committed: nothing to protect from this credential.
    pub(crate) fn succeeded(mut self) {
        self.done = true;
        self.uploads.clear(&self.key);
    }
}

impl Drop for PutAttempt {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let (Some(replaced), Some(now)) = (self.replaced, self.clock.unix_ms()) {
            self.uploads.record(self.key.clone(), replaced, now);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::clock::FakeClock;

    const WINDOW_MS: u64 = 30_000;

    fn attempt(
        uploads: &Arc<FailedUploads>,
        clock: &Arc<FakeClock>,
        holder: LockHolder,
        path: &str,
        replaced: Option<i64>,
    ) -> PutAttempt {
        PutAttempt::new(
            Arc::clone(uploads),
            Arc::clone(clock) as Arc<dyn WallClock>,
            FailedUploads::key(holder, &NamespacePath::parse(path).unwrap()),
            replaced.map(FileVersionId::new),
        )
    }

    #[test]
    fn a_failed_attempt_protects_its_version_for_the_window_only() {
        let uploads = Arc::new(FailedUploads::default());
        let clock = Arc::new(FakeClock::new(1_000_000));
        let device = LockHolder::Device(1);
        let key = FailedUploads::key(device, &NamespacePath::parse("/Dir/F").unwrap());
        drop(attempt(&uploads, &clock, device, "/Dir/F", Some(7)));
        assert_eq!(
            uploads.protected(&key, 1_000_000),
            Some(FileVersionId::new(7))
        );
        // The same path in another case is the same entry; another
        // credential is not.
        let lower = FailedUploads::key(device, &NamespacePath::parse("/dir/f").unwrap());
        assert_eq!(
            uploads.protected(&lower, 1_000_000),
            Some(FileVersionId::new(7))
        );
        let other = FailedUploads::key(
            LockHolder::Session(1),
            &NamespacePath::parse("/Dir/F").unwrap(),
        );
        assert_eq!(uploads.protected(&other, 1_000_000), None);
        let edge = 1_000_000 + i64::try_from(WINDOW_MS).unwrap();
        assert_eq!(
            uploads.protected(&key, edge - 1),
            Some(FileVersionId::new(7))
        );
        assert_eq!(uploads.protected(&key, edge), None);
        assert_eq!(uploads.len(), 0, "an expired entry is removed");

        // A new file (nothing replaced) is not recorded; success clears.
        drop(attempt(&uploads, &clock, device, "/new", None));
        assert_eq!(uploads.len(), 0);
        drop(attempt(&uploads, &clock, device, "/Dir/F", Some(7)));
        attempt(&uploads, &clock, device, "/Dir/F", Some(7)).succeeded();
        assert_eq!(uploads.protected(&key, 1_000_000), None);
    }

    #[test]
    fn the_record_is_bounded_and_forgets_the_oldest_first() {
        let uploads = Arc::new(FailedUploads::default());
        let clock = Arc::new(FakeClock::new(1_000_000));
        for i in 0..MAX_FAILED_UPLOADS {
            clock.advance(Duration::from_millis(1));
            drop(attempt(
                &uploads,
                &clock,
                LockHolder::Device(1),
                &format!("/f{i}"),
                Some(1),
            ));
        }
        assert_eq!(uploads.len(), MAX_FAILED_UPLOADS);
        clock.advance(Duration::from_millis(1));
        drop(attempt(
            &uploads,
            &clock,
            LockHolder::Device(1),
            "/last",
            Some(1),
        ));
        assert_eq!(uploads.len(), MAX_FAILED_UPLOADS);
        let now = clock.unix_ms().unwrap();
        let key =
            |p: &str| FailedUploads::key(LockHolder::Device(1), &NamespacePath::parse(p).unwrap());
        assert_eq!(uploads.protected(&key("/f0"), now), None, "the oldest went");
        assert!(uploads.protected(&key("/f1"), now).is_some());
        assert!(uploads.protected(&key("/last"), now).is_some());
        // Expired entries make room before anything live is forgotten.
        clock.advance(FAILED_UPLOAD_WINDOW);
        drop(attempt(
            &uploads,
            &clock,
            LockHolder::Device(1),
            "/fresh",
            Some(1),
        ));
        assert_eq!(uploads.len(), 1);
    }
}
