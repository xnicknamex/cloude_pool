//! Process kills at every provider call of the background jobs and of a
//! write (M7-2): the process dies right before, or right after, its Nth
//! call, for every N until the work ends by itself. No destructor runs, and
//! only what was persisted counts. After each kill the file is still held as
//! completely as before, and the next run finishes the work without leaving
//! anything behind.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cloude_pool::hosts::{Condition, HostId, Registry};
use cloude_pool::mirrors::Mirrors;
use cloude_pool::namespace::{Actor, CommitPrecondition, FileVersionId, MirrorChoice};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions};
use cloude_pool_backend::{
    Backend, BackendError, Body, BoxFuture, Capabilities, ListCursor, ListPage, ObjectName, Quota,
    Sink, StoredObject,
};
use common::mirror::World;
use common::{TestPool, data, metadata_path, open_at, p, raw_pool};
use futures_util::{StreamExt, stream};

const DAY: i64 = 24 * 3600 * 1000;
/// Two stripes of three shards.
const LEN: u64 = 300_000;

fn now() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    since.as_millis() as i64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Write,
    Copy,
    Repair,
    Move,
    Remove,
    Reclaim,
}

// ------------------------------------------------------------------ the child

static CALLS: AtomicU64 = AtomicU64::new(0);

struct Dying<B> {
    inner: B,
    at: u64,
    after: bool,
}

impl<B> Dying<B> {
    async fn call<T>(&self, call: impl Future<Output = T>) -> T {
        let dies = CALLS.fetch_add(1, Ordering::SeqCst) + 1 == self.at;
        if dies && !self.after {
            std::process::abort();
        }
        let out = call.await;
        if dies {
            std::process::abort();
        }
        out
    }
}

impl<B: Backend> Backend for Dying<B> {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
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
        Box::pin(self.call(self.inner.put(name, len, body)))
    }
    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(self.call(self.inner.get(name, range, sink)))
    }
    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(self.call(self.inner.head(name)))
    }
    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        Box::pin(self.call(self.inner.list(prefix, cursor, limit)))
    }
    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(self.call(self.inner.delete(name)))
    }
}

/// `<work> <N> <before|after> <state directory>`
const CHILD_ENV: &str = "CLOUDE_POOL_TEST_JOB_CRASH";

#[tokio::test]
#[ignore = "helper process for the job crash tests"]
async fn crash_child() {
    let Ok(given) = std::env::var(CHILD_ENV) else {
        return;
    };
    let mut words = given.splitn(4, ' ');
    let work = words.next().unwrap();
    let at: u64 = words.next().unwrap().parse().unwrap();
    let after = words.next() == Some("after");
    let (store, ns) = open_at(Path::new(words.next().unwrap())).await;
    let registry = Registry::new(&store);
    let mut set = BackendSet::new();
    for host in registry.hosts().await.unwrap() {
        for account in registry.accounts(host.id).await.unwrap() {
            let inner = registry.open_localdisk(&account).await.unwrap();
            set.insert(account.id, Arc::new(Dying { inner, at, after }));
        }
    }
    let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
    let options = PoolOptions {
        frames_per_stripe: Some(4),
        ..PoolOptions::default()
    };
    let (pool, _) = Pool::open(&store, keys, set, options).await.unwrap();
    let pool = Arc::new(pool);
    let mirrors = Mirrors::open(&store, Arc::clone(&pool)).await.unwrap();
    match work {
        "Write" => {
            let bytes = data(LEN, 2);
            let hosts: Vec<HostId> = ns
                .write_targets(&p("/f"))
                .await
                .unwrap()
                .into_iter()
                .collect();
            let staged = pool.write(&hosts, LEN, &mut &bytes[..]).await.unwrap();
            pool.commit(staged.version, &p("/f"), CommitPrecondition::Any)
                .await
                .unwrap();
        }
        "Reclaim" => {
            mirrors.reclaim(now() + 8 * DAY).await.unwrap();
        }
        _ => {
            mirrors.step(now()).await.unwrap();
        }
    }
}

// ----------------------------------------------------------------- the parent

struct Case {
    w: World,
    work: Work,
    hosts: Vec<HostId>,
    version: FileVersionId,
}

impl Case {
    /// Everything up to the work that is going to be interrupted.
    async fn new(work: Work) -> Self {
        let mut w = World::new().await;
        let mut hosts = vec![w.host("a", 4).await, w.host("b", 4).await];
        if work == Work::Remove {
            hosts.push(w.host("c", 4).await);
        }
        let system = Actor::system();
        for &host in hosts
            .iter()
            .filter(|h| work != Work::Copy || **h == hosts[0])
        {
            w.choose("/", host, Some(MirrorChoice::Include)).await;
        }
        w.open().await;
        let version = w.put("/f", &data(LEN, 1)).await;
        let last = *hosts.last().unwrap();
        match work {
            Work::Write => {}
            Work::Copy => w.choose("/", last, Some(MirrorChoice::Include)).await,
            Work::Repair => {
                for i in 0..2 {
                    for path in objects(&w, "b", i) {
                        if i == 0 {
                            std::fs::remove_file(path).unwrap();
                        } else {
                            let mut bytes = std::fs::read(&path).unwrap();
                            bytes[100] ^= 1;
                            std::fs::write(path, bytes).unwrap();
                        }
                    }
                }
                w.mirrors().repair(&p("/"), last, &system).await.unwrap();
            }
            Work::Move => {
                let account = w.accounts(last)[0];
                w.mirrors().start_drain(account, &system).await.unwrap();
            }
            Work::Remove => {
                let change = cloude_pool::mirrors::MirrorChange {
                    choice: Some(MirrorChoice::Exclude),
                    replace_below: false,
                };
                let path = p("/f");
                let seen = w.mirrors().preview(&path, last, change).await.unwrap();
                w.mirrors()
                    .confirm(&path, last, change, seen.token, &system)
                    .await
                    .unwrap();
            }
            Work::Reclaim => {
                w.put("/kept", &data(LEN, 3)).await;
                w.t().ns.delete(&p("/f")).await.unwrap();
            }
        }
        Self {
            w,
            work,
            hosts,
            version,
        }
    }

    /// Runs the work in a process that dies as told; whether it did die.
    async fn kill(&mut self, at: u64, after: bool) -> bool {
        self.w.mirrors = None;
        self.w.pool = None;
        let TestPool { dir, store, .. } = self.w.t.take().unwrap();
        store.close().await;
        let when = if after { "after" } else { "before" };
        let task = format!("{:?} {at} {when} {}", self.work, dir.path().display());
        let run = tokio::task::spawn_blocking(move || {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "crash_child", "--ignored", "--nocapture"])
                .env(CHILD_ENV, task)
                .stdin(Stdio::null())
                .output()
                .unwrap()
        });
        let run = run.await.unwrap();
        let told = String::from_utf8_lossy(&run.stderr);
        assert!(!told.contains("panicked"), "{told}");
        let (store, ns) = open_at(dir.path()).await;
        self.w.t = Some(TestPool { dir, store, ns });
        self.w.open().await;
        !run.status.success()
    }

    /// What must hold right after the kill, before anything else runs.
    async fn assert_safe(&self) {
        let w = &self.w;
        match self.work {
            Work::Write => {
                let now = w.read("/f").await;
                assert!(now == data(LEN, 1) || now == data(LEN, 2), "old or new");
            }
            Work::Reclaim => {
                assert!(w.t().ns.stat(&p("/f")).await.is_err());
                assert_eq!(w.read("/kept").await, data(LEN, 3));
            }
            _ => assert_eq!(w.read("/f").await, data(LEN, 1)),
        }
        // Every shard that counts exists; a repair starts from damage.
        if self.work != Work::Repair {
            let raw = raw_pool(&metadata_path(w.t().dir.path())).await;
            let counted: Vec<(i64, String)> = sqlx::query_as(
                "SELECT account_id, object_name FROM shard_objects \
                 WHERE state = 'stored' AND retiring = 0",
            )
            .fetch_all(&raw)
            .await
            .unwrap();
            raw.close().await;
            for (account, name) in counted {
                let (label, i) = w
                    .hosts
                    .iter()
                    .find_map(|(_, label, ids)| {
                        let i = ids.iter().position(|a| a.get() == account)?;
                        Some((label, i))
                    })
                    .unwrap();
                let object = w.roots.path().join(format!("{label}-{i}/objects/{name}"));
                assert!(object.exists(), "{label}-{i}/{name} counts but is gone");
            }
        }
        // Copies nobody asked to change, and the one being moved, are whole.
        let whole: &[HostId] = match self.work {
            Work::Reclaim => &[],
            Work::Write | Work::Move | Work::Remove => &self.hosts[..2],
            Work::Copy | Work::Repair => &self.hosts[..1],
        };
        for &host in whole {
            assert!(w.complete_on(self.version, host).await, "{host:?}");
        }
    }

    /// Lets the work end, and checks its result.
    async fn finish(&self) {
        let w = &self.w;
        for _ in 0..3 {
            w.mirrors().step(now() + DAY).await.unwrap();
        }
        let last = *self.hosts.last().unwrap();
        match self.work {
            Work::Write => {}
            Work::Copy | Work::Repair => {
                for account in w.accounts(self.hosts[0]) {
                    w.faults[account].set(Condition::Unavailable, None);
                }
                assert_eq!(w.read("/f").await, data(LEN, 1), "the new copy alone");
                for account in w.accounts(self.hosts[0]) {
                    w.faults[account].clear(Condition::Unavailable);
                }
                assert!(w.complete_on(self.version, last).await);
            }
            Work::Move => {
                assert!(w.complete_on(self.version, last).await);
                assert!(objects(w, "b", 0).is_empty(), "the account is empty");
            }
            Work::Remove => assert_eq!(w.objects_on(last), 0),
            Work::Reclaim => {
                for _ in 0..2 {
                    w.mirrors().reclaim(now() + 8 * DAY).await.unwrap();
                }
                // The kept file: two stripes of three shards on two hosts.
                assert_eq!(w.objects_on(self.hosts[0]), 6);
                assert_eq!(w.objects_on(last), 6);
            }
        }
        let files: usize = self.hosts.iter().map(|h| w.objects_on(*h)).sum();
        let rows = "SELECT COUNT(*) FROM shard_objects WHERE state <> 'absent'";
        assert_eq!(files as i64, w.sql_i64(rows).await, "strays, or missing");
        for (what, sql) in [
            (
                "planned",
                "SELECT COUNT(*) FROM shard_objects WHERE state = 'planned' OR retiring = 1 \
                 AND state <> 'absent'",
            ),
            ("reserved", "SELECT COUNT(*) FROM capacity_reservations"),
            (
                "co-located",
                "SELECT COUNT(*) FROM (SELECT 1 FROM shard_objects WHERE state <> 'absent' \
                 GROUP BY version_id, host_id, stripe, account_id HAVING COUNT(*) > 1)",
            ),
        ] {
            assert_eq!(w.sql_i64(sql).await, 0, "{what}");
        }
    }
}

fn objects(w: &World, label: &str, i: usize) -> Vec<PathBuf> {
    let dir = w.roots.path().join(format!("{label}-{i}/objects"));
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect()
}

/// Kills `work` at every call; at least `least` of them must exist.
async fn sweep(work: Work, least: u64) {
    let mut from = 1;
    loop {
        // A few at once; the first that ends by itself ends the sweep.
        let died: Vec<bool> = stream::iter(from..from + 4)
            .flat_map(|at| stream::iter([(at, false), (at, true)]))
            .map(|(at, after)| async move {
                println!("{work:?} call {at}, after: {after}");
                let mut case = Case::new(work).await;
                let died = case.kill(at, after).await;
                case.assert_safe().await;
                case.finish().await;
                died
            })
            .buffered(4)
            .collect()
            .await;
        from += 4;
        if died.contains(&false) {
            let calls = from - 5 + died.iter().filter(|d| **d).count() as u64 / 2;
            println!("{work:?}: {calls} calls");
            assert!(calls >= least, "only {calls} calls");
            return;
        }
    }
}

#[tokio::test]
async fn a_write_killed_at_any_call_is_all_or_nothing() {
    sweep(Work::Write, 12).await;
}

#[tokio::test]
async fn a_backfill_killed_at_any_call_is_finished_later() {
    sweep(Work::Copy, 6).await;
}

#[tokio::test]
async fn a_repair_killed_at_any_call_is_finished_later() {
    sweep(Work::Repair, 8).await;
}

#[tokio::test]
async fn a_move_killed_at_any_call_keeps_the_copy_whole() {
    sweep(Work::Move, 4).await;
}

#[tokio::test]
async fn a_removal_killed_at_any_call_keeps_the_other_mirrors() {
    sweep(Work::Remove, 12).await;
}

#[tokio::test]
async fn a_reclaim_killed_at_any_call_is_finished_later() {
    sweep(Work::Reclaim, 12).await;
}
