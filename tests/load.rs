//! Data through the pool in release builds (M7-3): throughput, memory,
//! staging, small files, ranges, a slow account, and a full disk. Local
//! folders, so the figures are upper bounds for real providers.
//! `cargo test --release --test load -- --ignored --nocapture --test-threads 1`

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use cloude_pool::clock::SystemClock;
use cloude_pool::hosts::{Backend, FaultyBackend, HostId, LocalDiskConfig, Registry};
use cloude_pool::namespace::{CommitPrecondition, FileVersionId, Namespace};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolError, PoolKeys, PoolOptions};
use common::{TestPool, data, open_at, p};
use futures_util::{StreamExt, stream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const MB: u64 = 1_000_000;

/// `len` bytes that repeat every 64 KiB + 1, so that no two frames agree.
struct Source {
    block: Arc<Vec<u8>>,
    at: u64,
    len: u64,
}

impl Source {
    fn new(len: u64) -> Self {
        Self {
            block: Arc::new(data(65_537, 9)),
            at: 0,
            len,
        }
    }
}

impl AsyncRead for Source {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let from = (self.at % self.block.len() as u64) as usize;
        let left = usize::try_from(self.len - self.at).unwrap();
        let n = left.min(buf.remaining()).min(self.block.len() - from);
        buf.put_slice(&self.block[from..from + n]);
        self.at += n as u64;
        Poll::Ready(Ok(()))
    }
}

/// Checks what is written against [`Source`], from offset `at`.
struct Check(Source);

impl AsyncWrite for Check {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let len = self.0.block.len();
        let from = (self.0.at % len as u64) as usize;
        let n = buf.len().min(len - from);
        assert!(buf[..n] == self.0.block[from..from + n], "wrong bytes");
        self.0.at += n as u64;
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct Site {
    t: TestPool,
    _roots: tempfile::TempDir,
    pool: Pool,
    hosts: Vec<HostId>,
    slow: Arc<cloude_pool::hosts::Faults>,
}

async fn site(accounts: &[usize]) -> Site {
    let t = TestPool::new().await;
    let roots = tempfile::tempdir().unwrap();
    let registry = Registry::new(&t.store);
    let ledger = CapacityLedger::new(&t.store);
    let mut set = BackendSet::new();
    let (mut hosts, mut slow) = (Vec::new(), None);
    for (h, &n) in accounts.iter().enumerate() {
        let host = common::target_host(&t.store, &format!("h{h}")).await.id;
        for i in 0..n {
            let root = roots.path().join(format!("{h}-{i}"));
            std::fs::create_dir_all(&root).unwrap();
            let mut config = LocalDiskConfig::new(root);
            config.quota_bytes = Some(1 << 40);
            config.max_objects = Some(1 << 30);
            config.max_object_bytes = Some(1 << 30);
            let label = format!("a{i}");
            let account = registry.add_localdisk_account(host, &label, config);
            let account = account.await.unwrap();
            let disk = registry.open_localdisk(&account).await.unwrap();
            let quota = disk.quota().await.unwrap();
            let caps = disk.capabilities();
            ledger.record(account.id, &quota, &caps).await.unwrap();
            let faulty = FaultyBackend::new(disk, Arc::new(SystemClock::new()));
            slow.get_or_insert(faulty.faults());
            set.insert(account.id, Arc::new(faulty));
        }
        hosts.push(host);
    }
    let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
    let opened = Pool::open(&t.store, keys, set, PoolOptions::default());
    let (pool, _) = opened.await.unwrap();
    Site {
        t,
        _roots: roots,
        pool,
        hosts,
        slow: slow.unwrap(),
    }
}

impl Site {
    async fn put(&self, path: &str, len: u64) -> FileVersionId {
        let mut source = Source::new(len);
        let staged = self.pool.write(&self.hosts, len, &mut source).await;
        let version = staged.unwrap().version;
        self.pool
            .commit(version, &p(path), CommitPrecondition::Any)
            .await
            .unwrap();
        version
    }

    async fn check(&self, version: FileVersionId, from: u64, to: u64) {
        let mut source = Source::new(to);
        source.at = from;
        let mut sink = Check(source);
        self.pool.read(version, from..to, &mut sink).await.unwrap();
        assert_eq!(sink.0.at, to);
    }

    /// Runs `work` and prints its speed, the memory the process held at
    /// most (Linux), and the largest staging folder.
    async fn measured<T>(&self, what: &str, bytes: u64, work: impl Future<Output = T>) -> T {
        reset_peak();
        let (done, staged) = (AtomicBool::new(false), AtomicU64::new(0));
        let staging = self.t.dir.path().join("staging");
        let watch = async {
            while !done.load(Ordering::Relaxed) {
                let used: u64 = std::fs::read_dir(&staging)
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.ok()?.metadata().ok())
                    .map(|m| m.len())
                    .sum();
                staged.fetch_max(used, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let start = Instant::now();
        let main = async {
            let out = work.await;
            done.store(true, Ordering::Relaxed);
            (out, start.elapsed())
        };
        let ((out, took), ()) = tokio::join!(main, watch);
        println!(
            "{what:<44} {:>7.2} s {:>7.0} MB/s, memory {:>5} MB, staging {:>5} MB",
            took.as_secs_f64(),
            bytes as f64 / 1e6 / took.as_secs_f64(),
            peak_mb(),
            staged.load(Ordering::Relaxed) / MB
        );
        out
    }
}

fn reset_peak() {
    // Linux: the peak starts again at the current size.
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn peak_mb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
    line.and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1000)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement; use a release build"]
async fn large_files_use_bounded_memory_and_staging() {
    let s = site(&[5]).await;
    let one = s.measured(
        "write 200 MB, one host",
        200 * MB,
        s.put("/small", 200 * MB),
    );
    one.await;
    let one = s.measured("write 3 GB, one host", 3000 * MB, s.put("/one", 3000 * MB));
    let version = one.await;
    let read = s.check(version, 0, 3000 * MB);
    s.measured("read it", 3000 * MB, read).await;

    let s = site(&[5, 8, 13]).await;
    let one = s.measured(
        "write 1 GB to three hosts",
        1000 * MB,
        s.put("/three", 1000 * MB),
    );
    let version = one.await;
    let many = stream::iter(0..8).for_each_concurrent(8, |i| {
        let s = &s;
        async move {
            s.put(&format!("/m{i}"), 100 * MB).await;
        }
    });
    s.measured("write 8 files of 100 MB at once, 3 hosts", 800 * MB, many)
        .await;
    let many = stream::iter(0..16).for_each_concurrent(16, |i| {
        let s = &s;
        async move { s.check(version, i * 60 * MB, (i + 1) * 60 * MB).await }
    });
    s.measured("16 readers of 60 MB at once", 960 * MB, many)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement; use a release build"]
async fn small_files_ranges_and_a_slow_account() {
    let s = site(&[5, 8, 13]).await;
    let count = 2000u64;
    let small = stream::iter(0..count).for_each_concurrent(8, |i| {
        let s = &s;
        async move {
            s.put(&format!("/f{i}"), 1000 + i * 7).await;
        }
    });
    let start = Instant::now();
    s.measured(
        "write 2,000 small files, 8 at once, 3 hosts",
        count * 8000,
        small,
    )
    .await;
    println!(
        "  {:.0} files/s",
        count as f64 / start.elapsed().as_secs_f64()
    );

    let version = s.put("/large", 500 * MB).await;
    let mut times = Vec::new();
    for i in 0..500u64 {
        let from = (i * 7_919_113) % (499 * MB);
        let start = Instant::now();
        s.check(version, from, from + 65_536).await;
        times.push(start.elapsed());
    }
    times.sort();
    println!(
        "64 KiB from a random place: median {:.1?}, 99 of 100 within {:.1?}",
        times[250], times[495]
    );
    s.slow.set_latency(Duration::from_millis(500));
    let write = s.put("/slow", 200 * MB);
    s.measured("write 200 MB, one account 500 ms late", 200 * MB, write)
        .await;
    let read = s.check(version, 0, 200 * MB);
    s.measured("read 200 MB, one account 500 ms late", 200 * MB, read)
        .await;
}

/// In `CLOUDE_POOL_SMALL_DISK`, a file system of about 200 MB for the state
/// directory: staging runs full, nothing is lost, and with room again the
/// next write works.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a small file system"]
async fn a_full_state_disk_refuses_writes_and_keeps_everything() {
    let state = std::env::var("CLOUDE_POOL_SMALL_DISK").expect("CLOUDE_POOL_SMALL_DISK");
    let state = std::path::Path::new(&state);
    let s = site(&[5]).await;
    let old = s.put("/f", 5 * MB).await;
    // The same pool, with its state on the small disk.
    let Site {
        t, _roots, pool, ..
    } = s;
    drop(pool);
    let TestPool { dir, store, .. } = t;
    store.close().await;
    for name in std::fs::read_dir(dir.path()).unwrap() {
        let name = name.unwrap();
        if name.file_type().unwrap().is_file() {
            std::fs::copy(name.path(), state.join(name.file_name())).unwrap();
        }
    }
    let (store, ns): (_, Namespace) = open_at(state).await;
    let registry = Registry::new(&store);
    let keys = || PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
    let set = BackendSet::open_localdisk(&registry).await.unwrap();
    let opened = Pool::open(&store, keys(), set, PoolOptions::default());
    let (pool, _) = opened.await.unwrap();

    // Fills the disk but for 40 MB: a stripe of 100 MB cannot be staged.
    let filler = state.join("filler");
    let write_filler = |mb: usize| std::fs::write(&filler, vec![1; mb * 1_000_000]);
    let mut mb = 200;
    while write_filler(mb).is_err() {
        mb -= 5;
    }
    write_filler(mb - 40).unwrap();
    let host = registry.hosts().await.unwrap()[0].id;
    let mut source = Source::new(300 * MB);
    let refused = pool
        .write(&[host], 300 * MB, &mut source)
        .await
        .unwrap_err();
    println!("staging full: {refused}");
    assert!(
        matches!(&refused, PoolError::WriteAborted { cleanup: Some(c), .. } if c.remaining == 0)
            && refused.to_string().contains("os error 28"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read_dir(state.join("staging")).unwrap().count(), 0);
    let mut sink = Check(Source::new(5 * MB));
    pool.read(old, 0..5 * MB, &mut sink).await.unwrap();

    // Not a byte left, also for the metadata.
    write_filler(mb).unwrap();
    let _ = std::fs::write(state.join("rest"), vec![1; 10_000_000]);
    let mut refusals = 0;
    for i in 0..200 {
        if let Err(e) = ns.create_dir(&p(&format!("/d{i}"))).await {
            println!("metadata full after {i} changes: {e}");
            refusals += 1;
            break;
        }
    }
    assert_eq!(refusals, 1);
    let mut sink = Check(Source::new(5 * MB));
    pool.read(old, 0..5 * MB, &mut sink).await.unwrap();

    std::fs::remove_file(&filler).unwrap();
    std::fs::remove_file(state.join("rest")).unwrap();
    ns.create_dir(&p("/after")).await.unwrap();
    let mut source = Source::new(10 * MB);
    let staged = pool.write(&[host], 10 * MB, &mut source).await.unwrap();
    pool.commit(staged.version, &p("/f"), CommitPrecondition::Any)
        .await
        .unwrap();
    drop(pool);
    store.close().await;
    let raw = common::raw_pool(&common::metadata_path(state)).await;
    assert_eq!(common::integrity_check(&raw).await, "ok");
}
