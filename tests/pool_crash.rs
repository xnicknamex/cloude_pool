//! Process kills at the write path's boundaries: mid-upload, after upload
//! but before commit, and right after commit. The killed process runs no
//! destructors; only what it persisted counts. A fresh process then opens
//! the same state directory and the pool recovers.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use cloude_pool::clock::{Clock, FakeClock};
use cloude_pool::hosts::{Backend, FaultyBackend, HostId, LocalDiskConfig, Registry};
use cloude_pool::namespace::{CommitPrecondition, VersionState};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions};
use common::{data, open_at, p};

const STATE_ENV: &str = "CLOUDE_POOL_TEST_CRASH_STATE";
const ROOTS_ENV: &str = "CLOUDE_POOL_TEST_CRASH_ROOTS";
const MODE_ENV: &str = "CLOUDE_POOL_TEST_CRASH_MODE";
const ACCOUNTS: usize = 5;
const OLD_LEN: u64 = 1024 * 1024 + 11;
const NEW_LEN: u64 = 1024 * 1024 + 22;

fn keys() -> PoolKeys {
    PoolKeys::new(KeyId::new(1), DataKey::from_bytes([3; 32]))
}

fn options() -> PoolOptions {
    PoolOptions {
        frames_per_stripe: Some(4),
        parallel_transfers: ACCOUNTS,
        ..PoolOptions::default()
    }
}

fn count_objects(roots: &Path) -> usize {
    (0..ACCOUNTS)
        .map(|i| {
            std::fs::read_dir(roots.join(format!("a{i}")).join("objects"))
                .map(|d| d.count())
                .unwrap_or(0)
        })
        .sum()
}

/// Child-process body: set up one host, commit `/f`, then write a new
/// version of it and stop at the boundary named by the mode. It reports
/// the boundary and waits to be killed.
#[tokio::test]
#[ignore = "helper process for the pool crash tests"]
async fn crash_child() {
    let (Ok(state), Ok(roots), Ok(mode)) = (
        std::env::var(STATE_ENV),
        std::env::var(ROOTS_ENV),
        std::env::var(MODE_ENV),
    ) else {
        return;
    };
    let roots = PathBuf::from(roots);
    let (store, _ns) = open_at(Path::new(&state)).await;
    let registry = Registry::new(&store);
    let ledger = CapacityLedger::new(&store);
    let host = registry.create_host("h", "local").await.unwrap();
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(0));
    let mut set = BackendSet::new();
    let mut slow = None;
    for i in 0..ACCOUNTS {
        let root = roots.join(format!("a{i}"));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = LocalDiskConfig::new(root);
        config.quota_bytes = Some(1 << 30);
        config.max_objects = Some(10_000);
        config.max_object_bytes = Some(1 << 28);
        let account = registry
            .add_localdisk_account(host.id, &format!("a{i}"), config)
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
        let faulty = FaultyBackend::new(disk, Arc::clone(&clock));
        if i == 3 {
            slow = Some(faulty.faults());
        }
        set.insert(account.id, Arc::new(faulty));
    }
    let (pool, _) = Pool::open(&store, keys(), set, options()).await.unwrap();
    let old = data(OLD_LEN, 1);
    let mut body = &old[..];
    let staged = pool.write(&[host.id], OLD_LEN, &mut body).await.unwrap();
    pool.commit(staged.version, &p("/f"), CommitPrecondition::Any)
        .await
        .unwrap();
    let before = count_objects(&roots);

    let new = data(NEW_LEN, 2);
    let mut body = &new[..];
    let hosts = [host.id];
    match mode.as_str() {
        "mid-upload" => {
            // One account never answers; report once the others stored
            // their shards of the first stripe.
            slow.unwrap().set_latency(Duration::from_secs(3600));
            let write = pool.write(&hosts, NEW_LEN, &mut body);
            let report = async {
                while count_objects(&roots) < before + ACCOUNTS - 1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                println!("\nCHILD {mode}");
                std::future::pending::<()>().await;
            };
            tokio::select! {
                result = write => panic!("write finished: {result:?}"),
                () = report => {}
            }
        }
        "uploaded" => {
            pool.write(&hosts, NEW_LEN, &mut body).await.unwrap();
            println!("\nCHILD {mode}");
        }
        "committed" => {
            let staged = pool.write(&hosts, NEW_LEN, &mut body).await.unwrap();
            pool.commit(staged.version, &p("/f"), CommitPrecondition::Any)
                .await
                .unwrap();
            println!("\nCHILD {mode}");
        }
        other => panic!("unknown mode {other}"),
    }
    let mut sink = Vec::new();
    std::io::stdin().read_to_end(&mut sink).unwrap();
}

struct Recovered {
    abandoned: usize,
    remaining: u64,
    current: Vec<u8>,
    objects: usize,
    staging_files: usize,
    reservations: u64,
}

/// Runs the child until it reports `mode`, kills it, and recovers.
async fn kill_at(mode: &str) -> Recovered {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let roots = dir.path().join("roots");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&roots).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "crash_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(STATE_ENV, &state)
        .env(ROOTS_ENV, &roots)
        .env(MODE_ENV, mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let expected = format!("CHILD {mode}");
    loop {
        let line = lines
            .next()
            .unwrap_or_else(|| panic!("child exited before {expected}"))
            .unwrap();
        if line == expected {
            break;
        }
    }
    // SIGKILL on Unix, TerminateProcess on Windows: no destructors run.
    child.kill().unwrap();
    child.wait().unwrap();

    let (store, ns) = open_at(&state).await;
    let registry = Registry::new(&store);
    let set = BackendSet::open_localdisk(&registry).await.unwrap();
    let (pool, report) = Pool::open(&store, keys(), set, options()).await.unwrap();
    let node = ns.stat(&p("/f")).await.unwrap();
    let mut current = Vec::new();
    pool.read_path(&p("/f"), 0..node.size_bytes.unwrap(), &mut current)
        .await
        .unwrap();
    for version in &report.abandoned {
        let v = ns.file_version(*version).await.unwrap();
        assert_eq!(v.state, VersionState::Abandoned);
    }
    let ledger = CapacityLedger::new(&store);
    let host = registry.hosts().await.unwrap()[0].id;
    assert_eq!(host, HostId::new(1));
    let reservations = ledger
        .candidates(host, &Default::default())
        .await
        .unwrap()
        .iter()
        .map(|c| c.reserved_objects)
        .sum();
    let recovered = Recovered {
        abandoned: report.abandoned.len(),
        remaining: report.cleanup.remaining,
        current,
        objects: count_objects(&roots),
        staging_files: std::fs::read_dir(state.join("staging")).unwrap().count(),
        reservations,
    };
    drop(pool);
    store.close().await;
    recovered
}

#[tokio::test]
async fn a_kill_mid_upload_keeps_the_old_version_and_removes_new_objects() {
    let r = kill_at("mid-upload").await;
    assert_eq!(r.abandoned, 1);
    assert_eq!(r.remaining, 0);
    assert_eq!(r.current, data(OLD_LEN, 1));
    // The old version's 5 stripes x 5 shards are all that remain.
    assert_eq!(r.objects, 25);
    assert_eq!(r.staging_files, 0);
    assert_eq!(r.reservations, 0);
}

#[tokio::test]
async fn a_kill_after_upload_before_commit_keeps_the_old_version() {
    let r = kill_at("uploaded").await;
    assert_eq!(r.abandoned, 1);
    assert_eq!(r.remaining, 0);
    assert_eq!(r.current, data(OLD_LEN, 1));
    assert_eq!(r.objects, 25);
    assert_eq!(r.reservations, 0);
}

#[tokio::test]
async fn a_kill_after_commit_keeps_the_new_version() {
    let r = kill_at("committed").await;
    assert_eq!(r.abandoned, 0);
    assert_eq!(r.current, data(NEW_LEN, 2));
    // Old and new versions are both retained.
    assert_eq!(r.objects, 50);
    assert_eq!(r.reservations, 0);
}
