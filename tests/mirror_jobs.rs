//! Mirror jobs (M5-2, ADR 0013 section 3): backfill of committed versions
//! to the hosts their policy targets, blocked targets, failed and
//! interrupted runs, cancellation, stale jobs, and the database rules that
//! let only a running job add shards to a committed version.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cloude_pool::clock::{Clock, SystemClock};
use cloude_pool::hosts::{
    AccountId, Backend, Condition, Faults, FaultyBackend, HostId, LocalDiskConfig, Registry,
};
use cloude_pool::mirrors::{JobState, MirrorError, Mirrors, RETRY_AFTER_MS, StepReport};
use cloude_pool::namespace::{Actor, CommitPrecondition, FileVersionId, MirrorChoice};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions};
use common::{TestPool, data, p, raw_pool};

const MIB: u64 = 1024 * 1024;
const NOW: i64 = 1_800_000_000_000;

struct World {
    t: Option<TestPool>,
    roots: tempfile::TempDir,
    faults: HashMap<AccountId, Arc<Faults>>,
    hosts: Vec<(HostId, String, Vec<AccountId>)>,
    pool: Option<Arc<Pool>>,
    mirrors: Option<Mirrors>,
}

impl World {
    async fn new() -> Self {
        Self {
            t: Some(TestPool::new().await),
            roots: tempfile::tempdir().unwrap(),
            faults: HashMap::new(),
            hosts: Vec::new(),
            pool: None,
            mirrors: None,
        }
    }

    fn t(&self) -> &TestPool {
        self.t.as_ref().unwrap()
    }

    /// A host of `accounts` local accounts; it starts as no target at all.
    async fn host(&mut self, label: &str, accounts: usize) -> HostId {
        let registry = Registry::new(&self.t().store);
        let ledger = CapacityLedger::new(&self.t().store);
        let host = registry.create_host(label, "local").await.unwrap().id;
        self.choose("/", host, None).await;
        let mut ids = Vec::new();
        for i in 0..accounts {
            let root = self.roots.path().join(format!("{label}-{i}"));
            std::fs::create_dir_all(&root).unwrap();
            let mut config = LocalDiskConfig::new(root);
            config.quota_bytes = Some(1 << 30);
            config.max_objects = Some(100_000);
            config.max_object_bytes = Some(256 * MIB);
            let account = registry
                .add_localdisk_account(host, &format!("a{i}"), config)
                .await
                .unwrap();
            let disk = registry.open_localdisk(&account).await.unwrap();
            ledger
                .record(
                    account.id,
                    &disk.quota().await.unwrap(),
                    &disk.capabilities(),
                )
                .await
                .unwrap();
            ids.push(account.id);
        }
        self.hosts.push((host, label.to_owned(), ids));
        host
    }

    fn accounts(&self, host: HostId) -> &[AccountId] {
        &self.hosts.iter().find(|(h, _, _)| *h == host).unwrap().2
    }

    async fn choose(&self, path: &str, host: HostId, choice: Option<MirrorChoice>) {
        self.t()
            .ns
            .set_mirror_choice(&p(path), host, choice, &Actor::system())
            .await
            .unwrap();
    }

    /// Opens the pool (four 64 KiB frames per stripe) and the jobs.
    async fn open(&mut self) {
        let registry = Registry::new(&self.t().store);
        let mut set = BackendSet::new();
        self.faults.clear();
        let clock = Arc::new(SystemClock::new()) as Arc<dyn Clock>;
        for host in registry.hosts().await.unwrap() {
            for account in registry.accounts(host.id).await.unwrap() {
                let disk = registry.open_localdisk(&account).await.unwrap();
                let faulty = FaultyBackend::new(disk, Arc::clone(&clock));
                self.faults.insert(account.id, faulty.faults());
                set.insert(account.id, Arc::new(faulty));
            }
        }
        let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
        let options = PoolOptions {
            frames_per_stripe: Some(4),
            ..PoolOptions::default()
        };
        let (pool, _) = Pool::open(&self.t().store, keys, set, options)
            .await
            .unwrap();
        let pool = Arc::new(pool);
        self.mirrors = Some(
            Mirrors::open(&self.t().store, Arc::clone(&pool))
                .await
                .unwrap(),
        );
        self.pool = Some(pool);
    }

    /// Closes and reopens everything, like a daemon restart.
    async fn restart(&mut self) {
        self.mirrors = None;
        self.pool = None;
        let t = self.t.take().unwrap().restart().await;
        self.t = Some(t);
        self.open().await;
    }

    fn mirrors(&self) -> &Mirrors {
        self.mirrors.as_ref().unwrap()
    }

    fn pool(&self) -> &Pool {
        self.pool.as_ref().unwrap()
    }

    async fn put(&self, path: &str, bytes: &[u8]) -> FileVersionId {
        let hosts: Vec<HostId> = self
            .t()
            .ns
            .write_targets(&p(path))
            .await
            .unwrap()
            .into_iter()
            .collect();
        let staged = self
            .pool()
            .write(&hosts, bytes.len() as u64, &mut &bytes[..])
            .await
            .unwrap();
        self.pool()
            .commit(staged.version, &p(path), CommitPrecondition::Any)
            .await
            .unwrap();
        staged.version
    }

    async fn read(&self, path: &str) -> Vec<u8> {
        let len = self
            .t()
            .ns
            .stat(&p(path))
            .await
            .unwrap()
            .size_bytes
            .unwrap();
        let mut out = Vec::new();
        self.pool()
            .read_path(&p(path), 0..len, &mut out)
            .await
            .unwrap();
        out
    }

    async fn complete_on(&self, version: FileVersionId, host: HostId) -> bool {
        self.pool()
            .host_copies(version)
            .await
            .unwrap()
            .iter()
            .any(|c| c.host == host && c.is_complete())
    }

    fn set_down(&self, host: HostId, down: bool) {
        for account in self.accounts(host) {
            let faults = &self.faults[account];
            if down {
                faults.set(Condition::Unavailable, None);
            } else {
                faults.clear(Condition::Unavailable);
            }
        }
    }

    fn objects_on(&self, host: HostId) -> usize {
        let label = &self.hosts.iter().find(|(h, _, _)| *h == host).unwrap().1;
        (0..self.accounts(host).len())
            .map(|i| {
                let dir: PathBuf = self.roots.path().join(format!("{label}-{i}/objects"));
                std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
            })
            .sum()
    }

    async fn sql_i64(&self, sql: &str) -> i64 {
        let raw = raw_pool(&common::metadata_path(self.t().dir.path())).await;
        let n = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(&raw)
            .await
            .unwrap();
        raw.close().await;
        n
    }

    async fn job_states(&self) -> Vec<(JobState, String)> {
        let mut jobs = self.mirrors().jobs(100).await.unwrap();
        jobs.reverse();
        jobs.into_iter().map(|j| (j.state, j.detail)).collect()
    }
}

/// Five 3+2 stripes on host A, then B as a second root target.
async fn two_hosts() -> (World, HostId, HostId) {
    let mut w = World::new().await;
    let a = w.host("A", 5).await;
    let b = w.host("B", 5).await;
    w.choose("/", a, Some(MirrorChoice::Include)).await;
    w.open().await;
    (w, a, b)
}

#[tokio::test]
async fn a_new_target_is_backfilled_and_serves_reads_alone() {
    let (w, a, b) = two_hosts().await;
    let first = data(MIB + 5, 1);
    let old = w.put("/f", &first).await;
    let current = data(MIB + 77, 2);
    let new = w.put("/f", &current).await;
    w.t().ns.create_dir(&p("/d")).await.unwrap();
    let small = data(1000, 3);
    let other = w.put("/d/s", &small).await;
    w.put("/empty", b"").await;
    // Nothing targets B yet: nothing to do.
    assert!(w.mirrors().step(NOW).await.unwrap().is_empty());

    w.choose("/", b, Some(MirrorChoice::Include)).await;
    let report = w.mirrors().step(NOW).await.unwrap();
    // The overwritten version is retained, so it is mirrored too; the
    // empty file has no shards.
    assert_eq!(
        report,
        StepReport {
            queued: 3,
            done: 3,
            ..StepReport::default()
        }
    );
    for version in [old, new, other] {
        assert!(w.complete_on(version, b).await, "{version:?}");
    }
    // B alone serves every file.
    w.set_down(a, true);
    assert_eq!(w.read("/f").await, current);
    assert_eq!(w.read("/d/s").await, small);
    w.set_down(a, false);

    // Repeated passes find nothing new: one job per version and host.
    assert!(w.mirrors().step(NOW + 1).await.unwrap().is_empty());
    assert_eq!(w.mirrors().jobs(100).await.unwrap().len(), 3);
    // Usage counts B's new objects once, and no reservation is left.
    assert_eq!(
        w.sql_i64("SELECT COUNT(*) FROM capacity_reservations")
            .await,
        0
    );
    let b_bytes = format!(
        "SELECT (SELECT SUM(bytes_used) FROM account_capacity c JOIN accounts a \
         ON a.id = c.account_id WHERE a.host_id = {0}) \
         - (SELECT SUM(object_len) FROM shard_objects WHERE host_id = {0} AND state = 'stored')",
        b.get()
    );
    assert_eq!(w.sql_i64(&b_bytes).await, 0);
    assert_eq!(
        w.objects_on(b) as i64,
        w.sql_i64(&format!(
            "SELECT COUNT(*) FROM shard_objects WHERE host_id = {} AND state = 'stored'",
            b.get()
        ))
        .await
    );
}

#[tokio::test]
async fn an_undersized_target_stays_blocked_and_is_retried_later() {
    let mut w = World::new().await;
    let a = w.host("A", 5).await;
    let c = w.host("C", 4).await;
    w.choose("/", a, Some(MirrorChoice::Include)).await;
    w.open().await;
    let big = w.put("/big", &data(MIB + 1, 1)).await;
    let small = w.put("/small", &data(100, 2)).await;
    w.choose("/", c, Some(MirrorChoice::Include)).await;

    let report = w.mirrors().step(NOW).await.unwrap();
    assert_eq!((report.done, report.blocked), (1, 1), "{report:?}");
    assert!(w.complete_on(small, c).await, "1+2 fits four accounts");
    let jobs = w.mirrors().jobs(10).await.unwrap();
    let blocked = jobs.iter().find(|j| j.version == big).unwrap();
    assert_eq!(blocked.state, JobState::Blocked);
    assert!(
        blocked.detail.contains("4 usable accounts"),
        "{}",
        blocked.detail
    );
    assert_eq!(blocked.retry_at_ms, Some(NOW + RETRY_AFTER_MS));
    // Nothing was recorded or stored for it on the host.
    assert_eq!(
        w.sql_i64(&format!(
            "SELECT COUNT(*) FROM shard_objects WHERE version_id = {} AND host_id = {}",
            big.get(),
            c.get()
        ))
        .await,
        0
    );

    // Not before its retry time; then again, still blocked, no new job.
    assert!(w.mirrors().step(NOW + 1).await.unwrap().is_empty());
    let report = w.mirrors().step(NOW + RETRY_AFTER_MS).await.unwrap();
    assert_eq!(report.blocked, 1, "{report:?}");
    assert_eq!(w.mirrors().jobs(10).await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_failed_run_leaves_nothing_and_a_retry_completes() {
    let (w, _, b) = two_hosts().await;
    let version = w.put("/f", &data(MIB + 1, 1)).await;
    w.choose("/", b, Some(MirrorChoice::Include)).await;
    // One of B's accounts refuses its next puts outright.
    w.faults[&w.accounts(b)[2]].fail_puts_before_store(100);

    let report = w.mirrors().step(NOW).await.unwrap();
    assert_eq!(report.blocked, 1, "{report:?}");
    let (state, detail) = w.job_states().await.remove(0);
    assert_eq!(state, JobState::Blocked);
    assert!(detail.contains("upload of stripe 0"), "{detail}");
    // What the run uploaded is gone again.
    assert_eq!(w.objects_on(b), 0);
    let live_on_b = format!(
        "SELECT COUNT(*) FROM shard_objects WHERE host_id = {} AND state <> 'absent'",
        b.get()
    );
    assert_eq!(w.sql_i64(&live_on_b).await, 0);
    assert_eq!(
        w.sql_i64("SELECT COUNT(*) FROM capacity_reservations")
            .await,
        0
    );

    w.faults[&w.accounts(b)[2]].fail_puts_before_store(0);
    let report = w.mirrors().step(NOW + RETRY_AFTER_MS).await.unwrap();
    assert_eq!(report.done, 1, "{report:?}");
    assert!(w.complete_on(version, b).await);
    // Exactly one copy, from attempt 2.
    let live = w.sql_i64(&live_on_b).await;
    assert!(live >= 10, "{live}");
    assert_eq!(w.objects_on(b) as i64, live);
    assert_eq!(
        w.sql_i64(&format!(
            "SELECT MIN(attempt) FROM shard_objects WHERE host_id = {} AND state = 'stored'",
            b.get()
        ))
        .await,
        2
    );
}

#[tokio::test]
async fn an_interrupted_run_is_cleaned_up_and_finished_after_a_restart() {
    let (mut w, _, b) = two_hosts().await;
    let version = w.put("/f", &data(4 * MIB, 1)).await;
    w.choose("/", b, Some(MirrorChoice::Include)).await;
    for account in w.accounts(b) {
        w.faults[account].set_latency(Duration::from_millis(100));
    }
    // The worker stops mid-run, as at a crash or shutdown.
    let stopped = tokio::time::timeout(Duration::from_millis(300), w.mirrors().step(NOW)).await;
    assert!(stopped.is_err(), "the run should still be going");
    assert_eq!(w.job_states().await[0].0, JobState::Running);
    let uploaded = w.objects_on(b);
    assert!(uploaded > 0, "some shards reached B before the stop");

    w.restart().await;
    assert_eq!(w.job_states().await[0].0, JobState::Queued);
    let report = w.mirrors().step(NOW + 1).await.unwrap();
    assert_eq!(report.done, 1, "{report:?}");
    assert!(w.complete_on(version, b).await);
    // The interrupted attempt was deleted first: one copy, no strays.
    let stored = format!(
        "SELECT COUNT(*) FROM shard_objects WHERE host_id = {} AND state = 'stored'",
        b.get()
    );
    let rows = w.sql_i64(&stored).await;
    assert_eq!(w.objects_on(b) as i64, rows);

    // A stop after the last stripe was recorded, before the job was marked
    // done: the next run finds the host complete and keeps its copy.
    let raw = raw_pool(&common::metadata_path(w.t().dir.path())).await;
    sqlx::query("UPDATE mirror_jobs SET state = 'running'")
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;
    w.restart().await;
    assert_eq!(w.mirrors().step(NOW + 2).await.unwrap().done, 1);
    assert_eq!(w.sql_i64(&stored).await, rows);
    assert_eq!(w.objects_on(b) as i64, rows);
}

#[tokio::test]
async fn a_policy_change_or_cancel_during_a_run_stops_it_and_removes_its_upload() {
    for cancel in [false, true] {
        let (w, _, b) = two_hosts().await;
        w.put("/f", &data(4 * MIB, 1)).await;
        w.choose("/", b, Some(MirrorChoice::Include)).await;
        for account in w.accounts(b) {
            w.faults[account].set_latency(Duration::from_millis(30));
        }
        let step = w.mirrors().step(NOW);
        let change = async {
            // Once B holds a shard, change the policy or cancel.
            while w.objects_on(b) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if cancel {
                let id = w.mirrors().jobs(1).await.unwrap()[0].id;
                w.mirrors().cancel(id).await.unwrap();
            } else {
                w.choose("/", b, None).await;
            }
        };
        let (report, ()) = tokio::join!(step, change);
        let report = report.unwrap();
        let (state, detail) = w.job_states().await.remove(0);
        assert_eq!(state, JobState::Cancelled, "{detail}");
        if cancel {
            assert_eq!(detail, "cancelled by the owner");
            assert_eq!(report.stopped, 0, "the owner's cancel is kept");
        } else {
            assert_eq!(detail, "the host is no longer a target of the file");
            assert_eq!(report.stopped, 1);
        }
        assert_eq!(w.objects_on(b), 0, "cancel={cancel}");
        assert_eq!(
            w.sql_i64(&format!(
                "SELECT COUNT(*) FROM shard_objects WHERE host_id = {} AND state <> 'absent'",
                b.get()
            ))
            .await,
            0
        );
    }
}

#[tokio::test]
async fn cancelled_jobs_wait_for_a_retry_or_a_policy_change() {
    let (w, _, b) = two_hosts().await;
    let f = w.put("/f", &data(1000, 1)).await;
    w.choose("/", b, Some(MirrorChoice::Include)).await;
    assert_eq!(w.mirrors().reconcile(NOW).await.unwrap().queued, 1);
    let id = w.mirrors().jobs(1).await.unwrap()[0].id;
    w.mirrors().cancel(id).await.unwrap();

    // Not run, and not queued again at the same policy generation.
    assert!(w.mirrors().step(NOW).await.unwrap().is_empty());
    assert!(!w.complete_on(f, b).await);
    assert!(matches!(
        w.mirrors().cancel(id).await,
        Err(MirrorError::WrongState { .. })
    ));
    w.mirrors().retry(id).await.unwrap();
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 1);
    assert!(w.complete_on(f, b).await);
    assert!(matches!(
        w.mirrors().retry(id).await,
        Err(MirrorError::WrongState { .. })
    ));

    // A later policy change queues a cancelled target again.
    w.choose("/", b, None).await;
    let g = w.put("/g", &data(1000, 2)).await;
    w.choose("/", b, Some(MirrorChoice::Include)).await;
    assert_eq!(w.mirrors().reconcile(NOW).await.unwrap().queued, 1);
    let id = w.mirrors().jobs(1).await.unwrap()[0].id;
    w.mirrors().cancel(id).await.unwrap();
    assert!(w.mirrors().step(NOW).await.unwrap().is_empty());
    w.t().ns.create_dir(&p("/other")).await.unwrap();
    w.choose("/other", b, Some(MirrorChoice::Exclude)).await;
    let report = w.mirrors().step(NOW).await.unwrap();
    assert_eq!((report.queued, report.done), (1, 1), "{report:?}");
    assert!(w.complete_on(g, b).await);
}

#[tokio::test]
async fn open_jobs_of_deleted_files_and_excluded_hosts_become_obsolete() {
    let mut w = World::new().await;
    let a = w.host("A", 5).await;
    let c = w.host("C", 4).await;
    w.choose("/", a, Some(MirrorChoice::Include)).await;
    w.open().await;
    w.put("/gone", &data(MIB + 1, 1)).await;
    w.put("/kept", &data(MIB + 1, 2)).await;
    w.choose("/", c, Some(MirrorChoice::Include)).await;
    assert_eq!(w.mirrors().step(NOW).await.unwrap().blocked, 2);

    w.t().ns.delete(&p("/gone")).await.unwrap();
    w.choose("/kept", c, Some(MirrorChoice::Exclude)).await;
    let report = w.mirrors().step(NOW + RETRY_AFTER_MS).await.unwrap();
    assert_eq!(report.obsolete, 2, "{report:?}");
    assert_eq!(report.blocked, 0);
    let details: Vec<String> = w.job_states().await.into_iter().map(|j| j.1).collect();
    assert_eq!(
        details,
        [
            "the file was deleted",
            "the host is no longer a target of the file"
        ]
    );
}

#[tokio::test]
async fn the_worker_count_is_a_bounded_setting() {
    let (w, _, b) = two_hosts().await;
    assert_eq!(w.mirrors().workers().await.unwrap(), 2);
    for bad in [0, 17] {
        assert!(matches!(
            w.mirrors().set_workers(bad).await,
            Err(MirrorError::InvalidWorkers)
        ));
    }
    w.mirrors().set_workers(4).await.unwrap();
    assert_eq!(w.mirrors().workers().await.unwrap(), 4);
    let versions = [
        w.put("/1", &data(1000, 1)).await,
        w.put("/2", &data(1000, 2)).await,
        w.put("/3", &data(MIB + 3, 3)).await,
        w.put("/4", &data(1000, 4)).await,
        w.put("/5", &data(1000, 5)).await,
    ];
    w.choose("/", b, Some(MirrorChoice::Include)).await;
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 5);
    for version in versions {
        assert!(w.complete_on(version, b).await);
    }
}

#[tokio::test]
async fn committed_versions_gain_shards_only_through_a_running_job() {
    let (w, _, b) = two_hosts().await;
    let version = w.put("/f", &data(1000, 1)).await.get();
    let account = w.accounts(b)[0].get();
    let raw = raw_pool(&common::metadata_path(w.t().dir.path())).await;
    let insert = |attempt: i64, index: i64| {
        format!(
            "INSERT INTO shard_objects (version_id, host_id, stripe, shard_index, account_id, \
             object_name, object_len, state, attempt) VALUES ({version}, {}, 0, {index}, \
             {account}, 'x{attempt}{index}', 10, 'planned', {attempt})",
            b.get()
        )
    };
    let run = |sql: String| {
        let raw = raw.clone();
        async move {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&raw)
                .await
                .map(|_| ())
        }
    };
    // No job, a write's attempt, or a job that is not running: refused.
    assert!(run(insert(1, 0)).await.is_err());
    run(format!(
        "INSERT INTO mirror_jobs (version_id, host_id, state, generation, attempt, \
         created_at_ms, updated_at_ms) VALUES ({version}, {}, 'queued', 0, 1, 0, 0)",
        b.get()
    ))
    .await
    .unwrap();
    assert!(run(insert(1, 0)).await.is_err());
    run("UPDATE mirror_jobs SET state = 'running'".into())
        .await
        .unwrap();
    assert!(run(insert(0, 0)).await.is_err());
    assert!(run(insert(2, 0)).await.is_err(), "another attempt");
    run(insert(1, 0)).await.unwrap();
    // Two indexes of a stripe never share an account.
    assert!(run(insert(1, 1)).await.is_err());
    // One row per slot that may exist, even on another account and in a
    // later attempt.
    let other = w.accounts(b)[1].get();
    run("UPDATE mirror_jobs SET attempt = 2".into())
        .await
        .unwrap();
    let same_slot = format!(
        "INSERT INTO shard_objects (version_id, host_id, stripe, shard_index, account_id, \
         object_name, object_len, state, attempt) VALUES ({version}, {}, 0, 0, {other}, \
         'y', 10, 'planned', 2)",
        b.get()
    );
    assert!(run(same_slot.clone()).await.is_err());
    run("UPDATE shard_objects SET state = 'absent' WHERE attempt = 1".into())
        .await
        .unwrap();
    run(same_slot).await.unwrap();
    // A job that is not running stores nothing.
    run("UPDATE mirror_jobs SET state = 'blocked'".into())
        .await
        .unwrap();
    assert!(
        run(
            "UPDATE shard_objects SET state = 'stored', mac = zeroblob(32) WHERE attempt = 2"
                .into()
        )
        .await
        .is_err()
    );
    run("UPDATE shard_objects SET state = 'absent' WHERE attempt = 2".into())
        .await
        .unwrap();
    assert!(
        run("DELETE FROM shard_objects WHERE attempt = 2".into())
            .await
            .is_err()
    );
    raw.close().await;
}

#[tokio::test]
async fn a_shard_that_encodes_differently_from_its_record_is_never_uploaded() {
    let (w, a, b) = two_hosts().await;
    let version = w.put("/f", &data(1000, 1)).await;
    // The record no longer matches what the key and content produce.
    let raw = raw_pool(&common::metadata_path(w.t().dir.path())).await;
    sqlx::query(
        "UPDATE shard_objects SET mac = zeroblob(32) \
         WHERE version_id = ? AND host_id = ? AND shard_index = 1",
    )
    .bind(version.get())
    .bind(a.get())
    .execute(&raw)
    .await
    .unwrap();
    raw.close().await;
    w.choose("/", b, Some(MirrorChoice::Include)).await;

    assert_eq!(w.mirrors().step(NOW).await.unwrap().blocked, 1);
    let (_, detail) = w.job_states().await.remove(0);
    assert!(detail.contains("encodes differently"), "{detail}");
    assert_eq!(w.objects_on(b), 0);
}
