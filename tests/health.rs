//! Account health (M6-1, ADR 0014 section 2): deadlines, backoff, the
//! whole-host breaker, and independent states, on a fake clock.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cloude_pool::clock::FakeClock;
use cloude_pool::hosts::{
    AccountId, AuthState, Backend, BackendError, Body, BoxFuture, Capabilities, Condition, HostId,
    ListCursor, ListPage, ObjectName, Quota, Reachability, Sink, StoredObject,
};
use cloude_pool::namespace::MirrorChoice;
use cloude_pool::storage::pool::{PoolError, ShardState};
use common::data;
use common::mirror::{MIB, World};

const START: u64 = 1_800_000_000_000;
/// Slow enough that healthy accounts' real writes end well within their
/// deadline: 30 s take at least 0.75 s.
const REAL_IO: Duration = Duration::from_millis(200);

async fn world(accounts: &[(&str, usize)]) -> (World, Vec<HostId>, Arc<FakeClock>) {
    let clock = Arc::new(FakeClock::new(START));
    let mut w = World::new().await;
    w.clock = Some(Arc::clone(&clock));
    let mut ids = Vec::new();
    for (label, n) in accounts {
        let host = w.host(label, *n).await;
        w.choose("/", host, Some(MirrorChoice::Include)).await;
        ids.push(host);
    }
    (w, ids, clock)
}

fn name(n: &str) -> ObjectName {
    ObjectName::new(n).unwrap()
}

/// Runs `future` while the clock moves on by `step` every few milliseconds.
async fn passing<T>(clock: &FakeClock, step: Duration, future: impl Future<Output = T>) -> T {
    let ticks = async {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            clock.advance(step);
        }
    };
    tokio::select! {
        value = future => value,
        () = ticks => unreachable!(),
    }
}

/// Counts what reaches the account, and lets puts hang.
struct Probe {
    inner: Arc<dyn Backend>,
    hang: Hang,
}

#[derive(Clone, Copy, PartialEq)]
enum Hang {
    No,
    /// The put stores its object and never answers.
    AfterStore,
    /// The put never answers and has stored nothing yet.
    BeforeStore,
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

impl Backend for Probe {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        CALLS.fetch_add(1, Ordering::SeqCst);
        self.inner.check()
    }
    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>> {
        self.inner.quota()
    }
    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(async move {
            if self.hang == Hang::BeforeStore {
                std::future::pending::<()>().await;
            }
            let stored = self.inner.put(name, len, body).await;
            if self.hang == Hang::AfterStore {
                std::future::pending::<()>().await;
            }
            stored
        })
    }
    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        CALLS.fetch_add(1, Ordering::SeqCst);
        self.inner.get(name, range, sink)
    }
    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        CALLS.fetch_add(1, Ordering::SeqCst);
        self.inner.head(name)
    }
    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        self.inner.list(prefix, cursor, limit)
    }
    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        self.inner.delete(name)
    }
}

/// Account 1 hangs in puts after storing.
fn hang_after(id: AccountId, inner: Arc<dyn Backend>) -> Arc<dyn Backend> {
    let hang = if id.get() == 1 {
        Hang::AfterStore
    } else {
        Hang::No
    };
    Arc::new(Probe { inner, hang })
}

/// Account 1 hangs in puts before storing.
fn hang_before(id: AccountId, inner: Arc<dyn Backend>) -> Arc<dyn Backend> {
    let hang = if id.get() == 1 {
        Hang::BeforeStore
    } else {
        Hang::No
    };
    Arc::new(Probe { inner, hang })
}

fn count(_: AccountId, inner: Arc<dyn Backend>) -> Arc<dyn Backend> {
    Arc::new(Probe {
        inner,
        hang: Hang::No,
    })
}

#[tokio::test]
async fn a_hanging_operation_times_out_and_its_account_goes_out() {
    let (mut w, hosts, clock) = world(&[("a", 5)]).await;
    w.open().await;
    let id = w.accounts(hosts[0])[0];
    w.faults[&id].set_latency(Duration::from_secs(3600));
    let backend = w.pool().backends().get(id).unwrap();
    for failures in 1..=3 {
        let wanted = name("x");
        let result = passing(&clock, Duration::from_secs(31), backend.head(&wanted)).await;
        assert!(matches!(result, Err(BackendError::TimedOut)), "{result:?}");
        assert_eq!(w.health().status(id).unwrap().failures, failures);
    }
    let h = w.health().status(id).unwrap();
    assert_eq!(h.reach, Reachability::Unavailable);
    assert!(!h.readable() && h.out_since_ms.is_some());
    // Refused without waiting: the clock stands still.
    let refused = backend.head(&name("x")).await;
    assert!(matches!(refused, Err(BackendError::Unavailable)));
}

#[tokio::test]
async fn a_timed_out_put_that_was_stored_is_reconciled() {
    let (mut w, hosts, clock) = world(&[("a", 5)]).await;
    w.wrap = Some(hang_after);
    w.open().await;
    let bytes = data(1000, 1);
    let write = async {
        w.pool()
            .write(&hosts, bytes.len() as u64, &mut &bytes[..])
            .await
    };
    let staged = passing(&clock, REAL_IO, write).await.unwrap();
    assert!(staged.failures.is_empty() && staged.hosts[0].is_complete());
}

#[tokio::test]
async fn a_timed_out_put_is_never_taken_for_absent() {
    let (mut w, hosts, clock) = world(&[("a", 3), ("b", 3)]).await;
    w.wrap = Some(hang_before);
    w.open().await;
    let bytes = data(1000, 2);
    let write = async {
        w.pool()
            .write(&hosts, bytes.len() as u64, &mut &bytes[..])
            .await
    };
    // `head` answers NotFound and localdisk promises settled absence, but
    // the put was cut off, not answered.
    let staged = passing(&clock, REAL_IO, write).await.unwrap();
    assert_eq!(staged.failures.len(), 1);
    assert_eq!(staged.failures[0].account.get(), 1);
    assert_eq!(staged.failures[0].state, ShardState::Planned);
    assert!(matches!(
        staged.failures[0].error,
        Some(BackendError::TimedOut)
    ));
}

#[tokio::test]
async fn a_whole_host_outage_causes_few_requests_and_no_repair() {
    let (mut w, hosts, clock) = world(&[("a", 5), ("b", 5)]).await;
    w.wrap = Some(count);
    w.open().await;
    let bytes = data(2 * MIB, 3);
    w.put("/f", &bytes).await;
    w.set_down(hosts[0], true);
    // Reads fall back to the other host, and take the accounts out.
    for _ in 0..6 {
        assert_eq!(w.read("/f").await, bytes);
    }
    // Parity accounts are only asked when needed; bring them out too.
    for &id in w.accounts(hosts[0]) {
        let backend = w.pool().backends().get(id).unwrap();
        for _ in 0..3 {
            let _ = backend.head(&name("x")).await;
        }
        assert!(!w.pool().backends().readable(id));
    }
    // An hour of outage with the prober running every second.
    CALLS.store(0, Ordering::SeqCst);
    let mut probes = 0;
    for _ in 0..3600 {
        clock.advance(Duration::from_secs(1));
        probes += w.health().probe_due().await.probed;
    }
    assert!((5..=25).contains(&probes), "{probes} probes for the host");
    assert_eq!(CALLS.load(Ordering::SeqCst) as u64, probes);
    let report = w.mirrors().step(i64::MAX / 2).await.unwrap();
    assert!(report.is_empty(), "{report:?}");
    // One answer brings the whole host back.
    w.set_down(hosts[0], false);
    clock.advance(Duration::from_secs(16 * 60));
    let report = w.health().probe_due().await;
    assert_eq!((report.probed, report.recovered.len()), (5, 5));
    assert_eq!(w.read("/f").await, bytes);
}

#[tokio::test]
async fn retry_after_is_respected_and_backoff_grows() {
    let (mut w, hosts, clock) = world(&[("a", 5)]).await;
    w.open().await;
    let id = w.accounts(hosts[0])[0];
    let limited = Condition::RateLimited {
        retry_after: Duration::from_secs(600),
    };
    w.faults[&id].set(limited, None);
    let backend = w.pool().backends().get(id).unwrap();
    assert!(backend.head(&name("x")).await.is_err());
    clock.advance(Duration::from_secs(100));
    let refused = backend.head(&name("x")).await;
    assert!(
        matches!(refused, Err(BackendError::RateLimited { retry_after: Some(d) }) if d.as_secs() == 500),
        "{refused:?}"
    );
    clock.advance(Duration::from_secs(499));
    assert_eq!(w.health().probe_due().await.probed, 0);
    w.faults[&id].clear(limited);
    clock.advance(Duration::from_secs(1));
    assert_eq!(w.health().probe_due().await.recovered, [id]);

    // An account alone: each failed probe waits longer, up to 15 minutes.
    w.faults[&id].set(Condition::Unavailable, None);
    for _ in 0..3 {
        let _ = backend.head(&name("x")).await;
    }
    let mut last = 0;
    for _ in 0..12 {
        let h = w.health().status(id).unwrap();
        let wait = u64::try_from(h.next_probe_at_ms.unwrap()).unwrap() - START;
        assert!(wait > last);
        last = wait;
        clock.advance(Duration::from_secs(15 * 60));
        assert_eq!(w.health().probe_due().await.probed, 1);
    }
    let h = w.health().status(id).unwrap();
    let now = START + 600_000 + 12 * 900_000;
    let wait = u64::try_from(h.next_probe_at_ms.unwrap()).unwrap() - now;
    assert!((450_000..=900_000).contains(&wait), "{wait}");
}

#[tokio::test]
async fn full_and_logged_out_are_independent_and_survive_a_restart() {
    let (mut w, hosts, clock) = world(&[("a", 6)]).await;
    w.open().await;
    let id = w.accounts(hosts[0])[0];
    let backend = w.pool().backends().get(id).unwrap();
    w.faults[&id].set(Condition::QuotaFull, None);
    let full = backend.put(&name("x"), 1, &mut &b"x"[..]).await;
    assert!(matches!(full, Err(BackendError::QuotaExceeded)));
    assert!(w.pool().backends().readable(id) && !w.pool().backends().writable(id));
    w.faults[&id].set(Condition::AuthExpired, None);
    assert!(backend.head(&name("x")).await.is_err());
    let h = w.health().status(id).unwrap();
    assert_eq!((h.auth, h.full), (AuthState::Expired, true));

    drop(backend);
    w.restart().await;
    assert_eq!(w.health().status(id).unwrap(), h);
    // Login does not make room.
    w.faults[&id].set(Condition::QuotaFull, None);
    clock.advance(Duration::from_secs(16 * 60));
    assert_eq!(w.health().probe_due().await.recovered, [id]);
    let h = w.health().status(id).unwrap();
    assert_eq!((h.auth, h.full), (AuthState::Valid, true));
    // New files go to the five others.
    w.put("/f", &data(1000, 4)).await;
    let on_full = format!(
        "SELECT COUNT(*) FROM shard_objects WHERE account_id = {}",
        id.get()
    );
    assert_eq!(w.sql_i64(&on_full).await, 0);
    // Space again: the quota refresh finds it.
    w.faults[&id].clear(Condition::QuotaFull);
    clock.advance(Duration::from_secs(16 * 60));
    w.health().probe_due().await;
    assert!(w.pool().backends().writable(id));
}

#[tokio::test]
async fn a_blocked_account_waits_for_the_owner() {
    let (mut w, hosts, clock) = world(&[("a", 5)]).await;
    w.open().await;
    let id = w.accounts(hosts[0])[0];
    w.faults[&id].set(Condition::Blocked, None);
    let backend = w.pool().backends().get(id).unwrap();
    assert!(backend.head(&name("x")).await.is_err());
    w.faults[&id].clear(Condition::Blocked);
    clock.advance(Duration::from_secs(30 * 24 * 3600));
    assert_eq!(w.health().probe_due().await.probed, 0);
    let refused = backend.head(&name("x")).await;
    assert!(matches!(refused, Err(BackendError::Blocked)));
    assert!(matches!(w.health().check(id).await, Some(Ok(()))));
    assert!(w.pool().backends().writable(id));
}

#[tokio::test]
async fn an_account_that_is_not_opened_is_not_observed() {
    let (mut w, hosts, clock) = world(&[("a", 5), ("b", 5)]).await;
    w.open().await;
    let bytes = data(MIB, 5);
    w.put("/f", &bytes).await;
    w.closed = w.accounts(hosts[0]).to_vec();
    w.restart().await;
    assert_eq!(w.read("/f").await, bytes);
    clock.advance(Duration::from_secs(3600));
    assert_eq!(w.health().probe_due().await.probed, 0);
    assert!(w.health().status(w.accounts(hosts[0])[0]).is_none());
    assert_eq!(w.sql_i64("SELECT COUNT(*) FROM account_health").await, 0);
}

#[tokio::test]
async fn objects_missing_or_damaged_say_nothing_against_the_account() {
    let (mut w, hosts, _) = world(&[("a", 5)]).await;
    w.open().await;
    let id = w.accounts(hosts[0])[0];
    let backend = w.pool().backends().get(id).unwrap();
    for _ in 0..10 {
        let missing = backend.head(&name("nothing")).await;
        assert!(matches!(missing, Err(BackendError::NotFound)));
    }
    assert!(w.health().status(id).unwrap().writable());
    // A write refused for want of accounts says so, and stages nothing.
    w.set_down(hosts[0], true);
    for _ in 0..3 {
        let _ = backend.head(&name("x")).await;
    }
    let bytes = data(1000, 6);
    let refused = w.pool().write(&hosts, 1000, &mut &bytes[..]).await;
    assert!(refused.is_err());
    // Five accounts are needed and one is out: try again later.
    let large = data(4 * MIB, 7);
    let few = w.pool().write(&hosts, 4 * MIB, &mut &large[..]).await;
    assert!(matches!(few, Err(PoolError::HostsOut { .. })), "{few:?}");
    // One more is disabled: waiting would not help.
    let other = w.accounts(hosts[0])[1];
    cloude_pool::hosts::Registry::new(&w.t().store)
        .set_account_enabled(other, false)
        .await
        .unwrap();
    let few = w.pool().write(&hosts, 4 * MIB, &mut &large[..]).await;
    assert!(
        matches!(few, Err(PoolError::NoHostPlaced { .. })),
        "{few:?}"
    );
}

#[tokio::test]
async fn a_replaced_backend_no_longer_reports_for_its_account() {
    let (mut w, hosts, _) = world(&[("a", 5)]).await;
    w.open().await;
    let id = w.accounts(hosts[0])[0];
    let old = w.pool().backends().get(id).unwrap();
    w.faults[&id].set(Condition::Blocked, None);
    // As a reconnected account gets a new backend.
    let registry = cloude_pool::hosts::Registry::new(&w.t().store);
    let account = registry.account(id).await.unwrap();
    let fresh = Arc::new(registry.open_localdisk(&account).await.unwrap());
    let new = w.health().guard(id, hosts[0], fresh);
    let late = old.head(&name("x")).await;
    assert!(matches!(late, Err(BackendError::Blocked)));
    assert!(w.health().status(id).unwrap().writable());
    assert!(matches!(
        new.head(&name("x")).await,
        Err(BackendError::NotFound)
    ));
}

#[tokio::test]
async fn failures_of_one_burst_count_once() {
    let (mut w, hosts, clock) = world(&[("a", 5)]).await;
    w.open().await;
    let id = w.accounts(hosts[0])[0];
    w.faults[&id].set(Condition::Unavailable, None);
    w.faults[&id].set_latency(Duration::from_secs(1));
    let backend = w.pool().backends().get(id).unwrap();
    let wanted = name("x");
    let burst = futures_util::future::join_all((0..20).map(|_| backend.head(&wanted)));
    passing(&clock, Duration::from_secs(1), burst).await;
    assert_eq!(w.health().status(id).unwrap().failures, 3);
}

#[tokio::test]
async fn the_first_answer_brings_the_whole_host_back() {
    let (mut w, hosts, clock) = world(&[("a", 5)]).await;
    w.open().await;
    w.set_down(hosts[0], true);
    for id in w.accounts(hosts[0]) {
        let backend = w.pool().backends().get(*id).unwrap();
        for _ in 0..3 {
            let _ = backend.head(&name("x")).await;
        }
    }
    w.set_down(hosts[0], false);
    let report = loop {
        clock.advance(Duration::from_millis(1));
        let report = w.health().probe_due().await;
        if report.probed > 0 {
            break report;
        }
    };
    assert_eq!((report.probed, report.recovered.len()), (5, 5));
}
