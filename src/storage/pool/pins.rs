//! Read pins: a removal must not delete shards under a read that chose its
//! sources before the surviving copies were complete.
//!
//! [`Pool::read`](super::Pool::read) takes a pin before it looks up the
//! version's shards and holds it until it ends. A removal first checks, in
//! a transaction, that enough other complete copies exist, and then waits
//! for the pins that are older than that check. A read that starts later
//! sees the surviving copies, so it does not need the retired ones. Pins
//! are in memory: no read survives a restart.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;

use crate::namespace::FileVersionId;

#[derive(Debug, Default)]
struct State {
    next: u64,
    live: BTreeMap<u64, FileVersionId>,
}

#[derive(Debug, Default)]
pub(super) struct Pins {
    state: Mutex<State>,
    released: Notify,
}

/// One running read of a version; dropping it releases the pin.
#[derive(Debug)]
pub(super) struct Pin {
    id: u64,
    pins: Arc<Pins>,
}

impl Drop for Pin {
    fn drop(&mut self) {
        self.pins.state().live.remove(&self.id);
        self.pins.released.notify_waiters();
    }
}

impl Pins {
    fn state(&self) -> MutexGuard<'_, State> {
        // Every holder makes one insert, remove, or scan.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn pin(self: &Arc<Self>, version: FileVersionId) -> Pin {
        let mut state = self.state();
        let id = state.next;
        state.next += 1;
        state.live.insert(id, version);
        Pin {
            id,
            pins: Arc::clone(self),
        }
    }

    /// Waits until every pin of `version` that exists now is released, at
    /// most `limit`. Returns whether they all were.
    pub(super) async fn drained(&self, version: FileVersionId, limit: Duration) -> bool {
        let before = self.state().next;
        let wait = async {
            loop {
                let released = self.released.notified();
                tokio::pin!(released);
                // Registered before the check, so no release is missed.
                released.as_mut().enable();
                if !self
                    .state()
                    .live
                    .range(..before)
                    .any(|(_, pinned)| *pinned == version)
                {
                    return;
                }
                released.await;
            }
        };
        tokio::time::timeout(limit, wait).await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_older_pins_of_the_version_are_waited_for() {
        let pins = Arc::new(Pins::default());
        let (v, other) = (FileVersionId::new(1), FileVersionId::new(2));
        let short = Duration::from_millis(20);
        let _unrelated = pins.pin(other);
        assert!(pins.drained(v, short).await);

        let old = pins.pin(v);
        assert!(!pins.drained(v, short).await, "an older read is running");
        let mut wait = Box::pin(pins.drained(v, Duration::from_secs(30)));
        assert!(tokio::time::timeout(short, &mut wait).await.is_err());
        // A read that starts after the wait began does not hold it up.
        let _newer = pins.pin(v);
        drop(old);
        assert!(wait.await);
    }
}
