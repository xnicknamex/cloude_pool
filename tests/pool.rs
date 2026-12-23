//! The content write/read path over local accounts with injected faults:
//! exact round trips, every k-of-n subset, mixed hosts, corruption, safe
//! overwrite, ambiguous uploads, crash recovery, and bounded staging.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cloude_pool::clock::{Clock, FakeClock};
use cloude_pool::hosts::{
    AccountId, Backend, BackendError, Capabilities, Condition, Faults, FaultyBackend, Host, HostId,
    Limit, LocalDiskConfig, ObjectName, Registry,
};
use cloude_pool::namespace::{
    Actor, CommitPrecondition, FileVersionId, MirrorChoice, MoveMode, NamespaceError, NodePin,
    VersionState,
};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{
    AccountUnavailable, BackendSet, CleanupReport, CopyDepth, Pool, PoolError, PoolKeys,
    PoolOptions, ShardState,
};
use common::{TestPool, data, p, raw_pool};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
/// Four 64 KiB frames per stripe: many stripes from little data.
const SMALL_STRIPES: u32 = 4;

struct World {
    pool: TestPool,
    roots: tempfile::TempDir,
    clock: Arc<FakeClock>,
    faults: HashMap<AccountId, Arc<Faults>>,
    roots_of: HashMap<AccountId, PathBuf>,
    hosts: Vec<(Host, Vec<AccountId>)>,
    content: Option<Pool>,
    key_id: u32,
}

impl World {
    async fn new() -> Self {
        Self {
            pool: TestPool::new().await,
            roots: tempfile::tempdir().unwrap(),
            clock: Arc::new(FakeClock::new(1_000)),
            faults: HashMap::new(),
            roots_of: HashMap::new(),
            hosts: Vec::new(),
            content: None,
            key_id: 1,
        }
    }

    /// Adds a host of `accounts` local accounts with 1 GiB quotas each.
    async fn host(&mut self, label: &str, accounts: usize) -> HostId {
        let registry = Registry::new(&self.pool.store);
        let ledger = CapacityLedger::new(&self.pool.store);
        let host = common::target_host(&self.pool.store, label).await;
        let mut ids = Vec::new();
        for i in 0..accounts {
            let root = self.roots.path().join(format!("{label}-{i}"));
            std::fs::create_dir_all(&root).unwrap();
            let mut config = LocalDiskConfig::new(root.clone());
            config.quota_bytes = Some(1 << 30);
            config.max_objects = Some(100_000);
            config.max_object_bytes = Some(256 * MIB);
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
            self.roots_of.insert(account.id, root);
            ids.push(account.id);
        }
        let id = host.id;
        self.hosts.push((host, ids));
        id
    }

    fn accounts(&self, host: HostId) -> &[AccountId] {
        &self.hosts.iter().find(|(h, _)| h.id == host).unwrap().1
    }

    /// Opens the content pool with fresh fault wrappers on every account.
    async fn open(&mut self, options: PoolOptions) -> cloude_pool::storage::pool::RecoveryReport {
        self.open_without(options, &[]).await
    }

    /// [`World::open`] with `away` unavailable, as if their plugin were
    /// missing from this run.
    async fn open_without(
        &mut self,
        options: PoolOptions,
        away: &[AccountId],
    ) -> cloude_pool::storage::pool::RecoveryReport {
        let registry = Registry::new(&self.pool.store);
        let mut set = BackendSet::new();
        self.faults.clear();
        for host in registry.hosts().await.unwrap() {
            for account in registry.accounts(host.id).await.unwrap() {
                let disk = registry.open_localdisk(&account).await.unwrap();
                let faulty = FaultyBackend::new(disk, Arc::clone(&self.clock) as Arc<dyn Clock>);
                self.faults.insert(account.id, faulty.faults());
                if away.contains(&account.id) {
                    let reason = AccountUnavailable::PluginMissing("away".into());
                    set.insert_unavailable(account.id, reason);
                } else {
                    set.insert(account.id, Arc::new(faulty));
                }
            }
        }
        let keys = PoolKeys::new(KeyId::new(self.key_id), DataKey::from_bytes([7; 32]));
        let (pool, report) = Pool::open(&self.pool.store, keys, set, options)
            .await
            .unwrap();
        self.content = Some(pool);
        report
    }

    async fn open_small(&mut self) -> cloude_pool::storage::pool::RecoveryReport {
        self.open(PoolOptions {
            frames_per_stripe: Some(SMALL_STRIPES),
            ..PoolOptions::default()
        })
        .await
    }

    fn pool(&self) -> &Pool {
        self.content.as_ref().unwrap()
    }

    async fn restart(mut self) -> Self {
        self.content = None;
        self.pool = self.pool.restart().await;
        self
    }

    async fn write(&self, hosts: &[HostId], bytes: &[u8]) -> Result<FileVersionId, PoolError> {
        let mut body = bytes;
        Ok(self
            .pool()
            .write(hosts, bytes.len() as u64, &mut body)
            .await?
            .version)
    }

    async fn put_file(&self, path: &str, hosts: &[HostId], bytes: &[u8]) -> FileVersionId {
        let version = self.write(hosts, bytes).await.unwrap();
        self.pool()
            .commit(version, &p(path), CommitPrecondition::Any)
            .await
            .unwrap();
        version
    }

    async fn read(&self, version: FileVersionId, range: std::ops::Range<u64>) -> Vec<u8> {
        let mut out = Vec::new();
        let n = self.pool().read(version, range, &mut out).await.unwrap();
        assert_eq!(n, out.len() as u64);
        out
    }

    /// Starts recording the gets of every account.
    fn record_gets(&self) {
        for faults in self.faults.values() {
            faults.record_gets();
        }
    }

    /// Objects touched and bytes asked for since [`World::record_gets`].
    fn fetched(&self) -> (std::collections::HashSet<ObjectName>, u64) {
        let mut objects = std::collections::HashSet::new();
        let mut bytes = 0;
        for faults in self.faults.values() {
            for (name, range) in faults.recorded_gets() {
                objects.insert(name);
                bytes += range.end - range.start;
            }
        }
        (objects, bytes)
    }

    async fn read_path(&self, path: &str) -> Vec<u8> {
        let node = self.pool.ns.stat(&p(path)).await.unwrap();
        let mut out = Vec::new();
        let len = node.size_bytes.unwrap();
        self.pool()
            .read_path(&p(path), 0..len, &mut out)
            .await
            .unwrap();
        out
    }

    fn metadata_path(&self) -> PathBuf {
        self.pool.dir.path().join("metadata.sqlite3")
    }

    /// (stripe, index, host, account, object name, state) of every shard row.
    async fn shard_rows(
        &self,
        version: FileVersionId,
    ) -> Vec<(u64, u8, i64, AccountId, String, String)> {
        let pool = raw_pool(&self.metadata_path()).await;
        let rows: Vec<(i64, i64, i64, i64, String, String)> = sqlx::query_as(
            "SELECT stripe, shard_index, host_id, account_id, object_name, state \
             FROM shard_objects WHERE version_id = ? ORDER BY host_id, stripe, shard_index",
        )
        .bind(version.get())
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows.into_iter()
            .map(|(s, i, h, a, n, st)| (s as u64, i as u8, h, AccountId::new(a), n, st))
            .collect()
    }

    /// Files under every account root (objects and anything else).
    fn stored_objects(&self) -> usize {
        self.roots_of
            .values()
            .map(|root| count_files(&root.join("objects")))
            .sum()
    }

    fn object_file(&self, account: AccountId, name: &str) -> PathBuf {
        self.roots_of[&account].join("objects").join(name)
    }

    fn staging_dir(&self) -> PathBuf {
        self.pool.dir.path().join("staging")
    }

    async fn reserved_rows(&self) -> i64 {
        let pool = raw_pool(&self.metadata_path()).await;
        let n = sqlx::query_scalar("SELECT COUNT(*) FROM capacity_reservations")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        n
    }
}

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter(|e| e.as_ref().unwrap().path().is_file())
                .count()
        })
        .unwrap_or(0)
}

fn aborted_cause(error: PoolError) -> (PoolError, Option<CleanupReport>) {
    match error {
        PoolError::WriteAborted { cause, cleanup, .. } => (*cause, cleanup),
        other => panic!("expected an aborted write, got {other:?}"),
    }
}

#[tokio::test]
async fn writes_go_only_to_the_mirror_targets_of_their_path() {
    let mut w = World::new().await;
    let five = w.host("five", 5).await;
    let eight = w.host("eight", 8).await;
    let thirteen = w.host("thirteen", 13).await;
    let four = w.host("four", 4).await;
    w.open_small().await;
    let ns = &w.pool.ns;
    ns.create_dir(&p("/d")).await.unwrap();
    ns.set_mirror_choice(
        &p("/d"),
        thirteen,
        Some(MirrorChoice::Exclude),
        &Actor::system(),
    )
    .await
    .unwrap();
    let targets: Vec<HostId> = ns
        .write_targets(&p("/d/f"))
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(targets, [five, eight, four]);

    let version = w.put_file("/d/f", &targets, &data(MIB, 3)).await;
    let copies = w.pool().host_copies(version).await.unwrap();
    let complete: Vec<HostId> = copies
        .iter()
        .filter(|c| c.is_complete())
        .map(|c| c.host)
        .collect();
    // Each host places on its own accounts; the four-account host cannot
    // take a 3+2 stripe and the excluded one gets nothing.
    assert_eq!(complete, [five, eight], "{copies:?}");
    assert!(copies.iter().all(|c| c.host != thirteen && c.host != four));
}

#[tokio::test]
async fn files_of_every_size_round_trip_exactly_on_every_host() {
    let mut w = World::new().await;
    let five = w.host("five", 5).await;
    let eight = w.host("eight", 8).await;
    w.open_small().await;
    let sizes = [
        0,
        1,
        1000,
        64 * KIB - 1,
        64 * KIB,
        64 * KIB + 1,
        MIB - 1,
        MIB,
        MIB + 1,
        3 * MIB + 12_345,
    ];
    for (i, &len) in sizes.iter().enumerate() {
        let bytes = data(len, i as u64);
        let path = format!("/f{i}");
        let version = w.put_file(&path, &[five, eight], &bytes).await;
        assert_eq!(w.read_path(&path).await, bytes, "size {len}");
        let copies = w.pool().host_copies(version).await.unwrap();
        if len == 0 {
            assert!(copies.is_empty(), "an empty file stores no shards");
        } else {
            assert_eq!(copies.len(), 2);
            assert!(
                copies.iter().all(|c| c.is_complete() && c.unknown == 0),
                "{copies:?}"
            );
        }
    }
    assert!(count_files(&w.staging_dir()) == 0, "staging is cleared");
    assert_eq!(
        w.reserved_rows().await,
        0,
        "committed writes keep no reservations"
    );
}

// ------------------------------------------------- row-granular streaming

/// Bytes of one shard header and of one 64 KiB cell.
const HEADER: u64 = 112;
const CELL: u64 = 64 * KIB;

/// A sink that notes how much had been fetched when its first byte came.
struct FirstByte<'a> {
    world: &'a World,
    fetched_at_first: Option<u64>,
    out: Vec<u8>,
}

impl tokio::io::AsyncWrite for FirstByte<'_> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.fetched_at_first.is_none() && !buf.is_empty() {
            self.fetched_at_first = Some(self.world.fetched().1);
        }
        self.out.extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn small_ranges_fetch_only_their_rows_whatever_the_stripe_size() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    let len = 3 * MIB + 12_345;
    let mut files = Vec::new();
    // One file in 4-frame stripes, one in a single 49-frame stripe.
    for (fps, seed) in [(4, 31), (64, 32)] {
        w.open(PoolOptions {
            frames_per_stripe: Some(fps),
            ..PoolOptions::default()
        })
        .await;
        let bytes = data(len, seed);
        let version = w.put_file(&format!("/fps-{fps}"), &[host], &bytes).await;
        files.push((version, bytes));
        w = w.restart().await;
    }
    w.open(PoolOptions::default()).await;
    let start = 2 * MIB + 1000;
    for (version, bytes) in &files {
        for range in [start..start + 4096, start..start + 1, len - 1..len] {
            w.record_gets();
            let got = w.read(*version, range.clone()).await;
            assert_eq!(got, bytes[range.start as usize..range.end as usize]);
            // k = 3 sources, each: its header and the rows of one frame,
            // which spans at most two.
            let (objects, total) = w.fetched();
            assert_eq!(objects.len(), 3, "{range:?}");
            assert!(total <= 3 * (HEADER + 2 * CELL), "{range:?}: {total}");
            // A healthy read needs no reconstruction: data shards only.
            let rows = w.shard_rows(*version).await;
            for object in &objects {
                let row = rows.iter().find(|r| r.4 == object.as_str()).unwrap();
                assert!(row.1 < 3, "parity shard {} read", row.1);
            }
        }
    }
}

#[tokio::test]
async fn bytes_before_the_first_one_sent_do_not_grow_with_the_stripe() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    let len = 3 * MIB;
    let mut files = Vec::new();
    for (fps, seed) in [(16, 41), (64, 42)] {
        w.open(PoolOptions {
            frames_per_stripe: Some(fps),
            ..PoolOptions::default()
        })
        .await;
        let bytes = data(len, seed);
        let version = w.put_file(&format!("/fps-{fps}"), &[host], &bytes).await;
        files.push((version, bytes));
        w = w.restart().await;
    }
    w.open(PoolOptions {
        read_window_frames: 4,
        read_ahead: 1,
        ..PoolOptions::default()
    })
    .await;
    let mut firsts = Vec::new();
    for (version, bytes) in &files {
        w.record_gets();
        let mut sink = FirstByte {
            world: &w,
            fetched_at_first: None,
            out: Vec::new(),
        };
        let n = w.pool().read(*version, 0..len, &mut sink).await.unwrap();
        assert_eq!(n, len);
        assert_eq!(&sink.out, bytes);
        // Before the first byte: the headers and the first window's rows,
        // perhaps with the next window's rows begun (4 frames are under two
        // rows; one more row for a straddling frame, per window). The whole
        // first stripe would be 3 * 1 MiB for 64 frames.
        let first = sink.fetched_at_first.unwrap();
        assert!(first <= 3 * (HEADER + 6 * CELL), "{first}");
        firsts.push(first);
    }
    // Same windows, same bytes: a stripe four times larger costs nothing
    // more before the first byte.
    assert_eq!(firsts[0], firsts[1]);
}

#[tokio::test]
async fn read_ahead_stays_bounded_and_overlaps_downloads_with_sending() {
    use tokio::io::AsyncReadExt;

    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open(PoolOptions {
        frames_per_stripe: Some(64),
        read_window_frames: 4,
        read_ahead: 2,
        ..PoolOptions::default()
    })
    .await;
    let len = 4 * MIB;
    let bytes = data(len, 51);
    let version = w.put_file("/big", &[host], &bytes).await;
    w.record_gets();
    // A client that reads nothing yet: the sink fills after 1 KiB.
    let (mut sink, mut client) = tokio::io::duplex(1024);
    let read = async {
        let result = w.pool().read(version, 0..len, &mut sink).await;
        drop(sink);
        result
    };
    let client = async {
        let mut last = u64::MAX;
        let mut quiet = 0;
        while quiet < 10 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let now = w.fetched().1;
            if now == last {
                quiet += 1;
            } else {
                (last, quiet) = (now, 0);
            }
        }
        let mut out = Vec::new();
        client.read_to_end(&mut out).await.unwrap();
        (last, out)
    };
    let (result, (while_blocked, out)) = tokio::join!(read, client);
    assert_eq!(result.unwrap(), len);
    assert_eq!(out, bytes);
    // While the first window waits in the sink, later windows were still
    // fetched: downloads overlap sending.
    assert!(while_blocked > 3 * (HEADER + 2 * CELL), "{while_blocked}");
    // But only up to read_ahead + 2 windows of 4 frames (16 frames: under
    // six rows, plus one straddling row) per source, never the whole file.
    assert!(while_blocked <= 3 * (HEADER + 7 * CELL), "{while_blocked}");
}

#[tokio::test]
async fn a_copy_failing_partway_through_a_stripe_is_replaced_there() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open(PoolOptions {
        frames_per_stripe: Some(64),
        read_window_frames: 4,
        ..PoolOptions::default()
    })
    .await;
    let len = 2 * MIB + 777;
    let bytes = data(len, 61);
    let version = w.put_file("/partway", &[host], &bytes).await;
    // Data shard 0 keeps its header and first two rows only: its first
    // windows read fine, later ranged gets fail.
    let rows = w.shard_rows(version).await;
    let (_, _, _, account, name, _) = rows.iter().find(|r| r.0 == 0 && r.1 == 0).unwrap();
    let path = w.object_file(*account, name);
    let object = std::fs::read(&path).unwrap();
    std::fs::write(&path, &object[..(HEADER + 2 * CELL) as usize]).unwrap();

    w.record_gets();
    assert_eq!(w.read(version, 0..len).await, bytes);
    let (objects, _) = w.fetched();
    // Shard 0 served the start, then parity took its place mid-stripe.
    assert_eq!(objects.len(), 4);
    let shard0 = ObjectName::new(name.clone()).unwrap();
    let shard0_gets = w.faults[account]
        .recorded_gets()
        .into_iter()
        .filter(|(n, _)| *n == shard0)
        .count();
    assert!(shard0_gets >= 3, "header, early rows, and the failing get");
}

#[tokio::test]
async fn a_late_account_is_waited_for_once_per_read() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open(PoolOptions {
        frames_per_stripe: Some(32),
        read_window_frames: 4,
        ..PoolOptions::default()
    })
    .await;
    let len = 6 * MIB + 5;
    let bytes = data(len, 62);
    let version = w.put_file("/late", &[host], &bytes).await;
    let slow = w.accounts(host)[0];
    w.faults[&slow].set_latency(Duration::from_millis(400));
    w.record_gets();
    // The latency runs on the fake clock: let it pass with real time.
    let clock = Arc::clone(&w.clock);
    let ticking = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            clock.advance(Duration::from_millis(10));
        }
    });
    assert_eq!(w.read(version, 0..len).await, bytes);
    // Its header and one window, in one of three stripes and more.
    assert_eq!(w.faults[&slow].recorded_gets().len(), 2);

    // Two late sources and one good spare: one late copy is used again, and
    // then kept instead of being exchanged for the other.
    w.faults[&slow].set_latency(Duration::ZERO);
    let rows = w.shard_rows(version).await;
    let holder = |index: u8| rows.iter().find(|r| r.0 == 0 && r.1 == index).unwrap().3;
    for index in [0, 1] {
        w.faults[&holder(index)].set_latency(Duration::from_millis(400));
    }
    w.faults[&holder(4)].set_corrupt_reads(true);
    w.record_gets();
    assert_eq!(w.read(version, 0..MIB).await, bytes[..MIB as usize]);
    let opened = |index: u8| {
        let gets = w.faults[&holder(index)].recorded_gets();
        gets.iter().filter(|(_, range)| range.start == 0).count()
    };
    assert_eq!(opened(0) + opened(1), 3);
    ticking.abort();
}

#[tokio::test]
async fn a_damaged_header_costs_only_its_own_get() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open(PoolOptions {
        frames_per_stripe: Some(64),
        ..PoolOptions::default()
    })
    .await;
    let len = 3 * MIB;
    let bytes = data(len, 71);
    let version = w.put_file("/header", &[host], &bytes).await;
    // Every get from shard 0's account comes back with its first byte
    // inverted: that copy's header no longer parses.
    let rows = w.shard_rows(version).await;
    let (_, _, _, account, _, _) = rows.iter().find(|r| r.0 == 0 && r.1 == 0).unwrap();
    w.faults[account].set_corrupt_reads(true);
    w.record_gets();
    let start = MIB + 5;
    assert_eq!(
        w.read(version, start..start + 4096).await,
        bytes[start as usize..start as usize + 4096]
    );
    // Its header is dropped on arrival and parity takes over: four headers
    // and three sources' rows, no whole-object downloads to find the culprit.
    let (objects, total) = w.fetched();
    assert_eq!(objects.len(), 4);
    assert!(total <= 4 * HEADER + 3 * 2 * CELL, "{total}");
}

#[tokio::test]
async fn ranges_return_exact_bytes_across_frames_and_stripes() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    // Stripes are 256 KiB of plaintext; frames 64 KiB.
    let len = 2 * MIB + 777;
    let bytes = data(len, 9);
    let version = w.put_file("/r", &[host], &bytes).await;
    let s = 256 * KIB;
    for range in [
        0..1,
        0..len,
        len - 1..len,
        5..5,
        64 * KIB - 3..64 * KIB + 3,
        s - 1..s + 1,
        s - 100..3 * s + 100,
        len - 777..len,
        100_000..1_900_000,
    ] {
        let got = w.read(version, range.clone()).await;
        assert_eq!(
            got,
            &bytes[range.start as usize..range.end as usize],
            "{range:?}"
        );
    }
    let mut out = Vec::new();
    for (start, end) in [(0, len + 1), (len, len + 1), (10, 5)] {
        assert!(matches!(
            w.pool().read(version, start..end, &mut out).await,
            Err(PoolError::RangeNotSatisfiable { .. })
        ));
    }
    assert!(out.is_empty());
}

/// Hides every object of `version` except the indexes in `keep`.
async fn hide_all_but(
    w: &World,
    version: FileVersionId,
    host: i64,
    keep: &[u8],
) -> Vec<(AccountId, ObjectName)> {
    let mut hidden = Vec::new();
    for (_, index, h, account, name, _) in w.shard_rows(version).await {
        if h == host && !keep.contains(&index) {
            let name = ObjectName::new(name).unwrap();
            w.faults[&account].hide(&name);
            hidden.push((account, name));
        }
    }
    hidden
}

fn unhide(w: &World, hidden: &[(AccountId, ObjectName)]) {
    for (account, name) in hidden {
        w.faults[account].unhide(name);
    }
}

fn subsets(n: u8, k: usize) -> Vec<Vec<u8>> {
    (0u32..1 << n)
        .filter(|mask| mask.count_ones() as usize == k)
        .map(|mask| (0..n).filter(|i| mask & (1 << i) != 0).collect())
        .collect()
}

#[tokio::test]
async fn every_k_of_n_subset_restores_exact_bytes() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    // 3+2 over three stripes (the last one short), and 1+2 over two.
    for (len, n, k, seed) in [(MIB + 300_000, 5u8, 3usize, 1u64), (300_000, 3, 1, 2)] {
        let bytes = data(len, seed);
        let version = w.put_file(&format!("/k{k}"), &[host], &bytes).await;
        let all = subsets(n, k);
        assert_eq!(all.len(), if k == 3 { 10 } else { 3 });
        for keep in all {
            let hidden = hide_all_but(&w, version, host.get(), &keep).await;
            assert_eq!(w.read(version, 0..len).await, bytes, "indexes {keep:?}");
            unhide(&w, &hidden);
        }
        // One index too few fails without writing unverified bytes.
        let keep: Vec<u8> = (0..k as u8 - 1).collect();
        let hidden = hide_all_but(&w, version, host.get(), &keep).await;
        let mut out = Vec::new();
        assert!(matches!(
            w.pool().read(version, 0..len, &mut out).await,
            Err(PoolError::NotEnoughShards { stripe: 0, .. })
        ));
        assert!(out.is_empty());
        unhide(&w, &hidden);
    }
}

#[tokio::test]
async fn distinct_indexes_from_different_hosts_combine() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    let b = w.host("b", 6).await;
    w.open_small().await;
    let bytes = data(MIB + 5, 3);
    let version = w.put_file("/m", &[a, b], &bytes).await;
    // Neither host alone has three indexes; together they have four.
    let ha = hide_all_but(&w, version, a.get(), &[3, 4]).await;
    let hb = hide_all_but(&w, version, b.get(), &[0, 1]).await;
    assert_eq!(w.read(version, 0..bytes.len() as u64).await, bytes);
    unhide(&w, &ha);
    unhide(&w, &hb);

    // Index 0 comes from host a; the replacements for the missing indexes
    // 1 and 2 must come from host b, never a second copy of index 0.
    let ha = hide_all_but(&w, version, a.get(), &[0, 3, 4]).await;
    assert_eq!(w.read(version, 0..bytes.len() as u64).await, bytes);
    unhide(&w, &ha);

    // A whole host unavailable: the other one serves everything.
    for account in w.accounts(a).to_vec() {
        w.faults[&account].set(Condition::Unavailable, None);
    }
    assert_eq!(w.read(version, 0..bytes.len() as u64).await, bytes);
}

#[tokio::test]
async fn corrupt_swapped_and_truncated_shards_are_bypassed() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let len = MIB + 70_000;
    let bytes = data(len, 4);
    let version = w.put_file("/c", &[host], &bytes).await;
    let rows = w.shard_rows(version).await;
    let row = |stripe: u64, index: u8| {
        rows.iter()
            .find(|r| r.0 == stripe && r.1 == index)
            .cloned()
            .unwrap()
    };

    // Reads from one account come back corrupted.
    let (_, _, _, acc0, _, _) = row(0, 0);
    w.faults[&acc0].set_corrupt_reads(true);
    assert_eq!(w.read(version, 0..len).await, bytes);
    w.faults[&acc0].set_corrupt_reads(false);

    // Stripe 0 index 0 replaced by stripe 1 index 0 (a valid object of the
    // wrong identity), and stripe 0 index 1 truncated.
    let (_, _, _, acc_a, name_a, _) = row(0, 0);
    let (_, _, _, acc_b, name_b, _) = row(1, 0);
    let (_, _, _, acc_c, name_c, _) = row(0, 1);
    let target = w.object_file(acc_a, &name_a);
    let original = std::fs::read(&target).unwrap();
    let foreign = std::fs::read(w.object_file(acc_b, &name_b)).unwrap();
    // Same length is needed for the backend to serve the full range.
    assert_eq!(original.len(), foreign.len());
    std::fs::write(&target, &foreign).unwrap();
    let truncated = w.object_file(acc_c, &name_c);
    let mut short = std::fs::read(&truncated).unwrap();
    let flip = short.len() / 2;
    short[flip] ^= 0x40;
    std::fs::write(&truncated, &short).unwrap();
    assert_eq!(w.read(version, 0..len).await, bytes);

    // With a third index of stripe 0 also damaged, only two good indexes
    // remain: the read fails, and only verified bytes reached the sink.
    let (_, _, _, acc_d, name_d, _) = row(0, 2);
    let damaged = w.object_file(acc_d, &name_d);
    let mut bad = std::fs::read(&damaged).unwrap();
    let last = bad.len() - 100;
    bad[last] ^= 1;
    std::fs::write(&damaged, &bad).unwrap();
    let mut out = Vec::new();
    let result = w.pool().read(version, 0..len, &mut out).await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(
        out,
        &bytes[..out.len()],
        "the sink holds only a verified prefix"
    );
}

#[tokio::test]
async fn one_complete_host_acknowledges_and_others_report_failures() {
    let mut w = World::new().await;
    let good = w.host("good", 5).await;
    let flaky = w.host("flaky", 5).await;
    w.open_small().await;
    let broken = w.accounts(flaky)[2];
    w.faults[&broken].set(Condition::QuotaFull, None);
    let bytes = data(MIB + 1, 5);
    let mut body = &bytes[..];
    let staged = w
        .pool()
        .write(&[good, flaky], bytes.len() as u64, &mut body)
        .await
        .unwrap();
    assert!(!staged.failures.is_empty());
    assert!(
        staged
            .failures
            .iter()
            .all(|f| f.host == flaky && f.account == broken)
    );
    assert!(
        staged
            .failures
            .iter()
            .all(|f| f.state == ShardState::Absent)
    );
    let complete: Vec<_> = staged
        .hosts
        .iter()
        .map(|c| (c.host, c.is_complete()))
        .collect();
    assert_eq!(complete, [(good, true), (flaky, false)]);
    // Stripes never sent to the failed host are known absent, not unknown.
    assert!(
        staged.hosts.iter().all(|c| c.unknown == 0),
        "{:?}",
        staged.hosts
    );
    w.pool()
        .commit(staged.version, &p("/one"), CommitPrecondition::Any)
        .await
        .unwrap();
    assert_eq!(w.read_path("/one").await, bytes);
}

#[tokio::test]
async fn a_failed_overwrite_keeps_the_previous_version_and_deletes_its_objects() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    let b = w.host("b", 5).await;
    w.open_small().await;
    let old = data(MIB + 10, 6);
    let first = w.put_file("/f", &[a, b], &old).await;
    let objects = w.stored_objects();

    // One account of each host refuses writes: no host can be complete.
    w.faults[&w.accounts(a)[0]].set(Condition::Unavailable, None);
    w.faults[&w.accounts(b)[4]].set(Condition::AuthExpired, None);
    let new = data(MIB + 20, 7);
    let (cause, cleanup) = aborted_cause(w.write(&[a, b], &new).await.unwrap_err());
    assert!(
        matches!(cause, PoolError::NoCompleteHost { .. }),
        "{cause:?}"
    );
    assert_eq!(cleanup.unwrap().remaining, 0);
    assert_eq!(w.stored_objects(), objects, "every new object was deleted");
    assert_eq!(w.reserved_rows().await, 0);

    let node = w.pool.ns.stat(&p("/f")).await.unwrap();
    assert_eq!(node.current_version, Some(first));
    assert_eq!(w.read_path("/f").await, old);

    // A successful overwrite retains the old version as readable history.
    w.faults[&w.accounts(a)[0]].clear(Condition::Unavailable);
    let second = w.put_file("/f", &[a], &new).await;
    assert_eq!(w.read_path("/f").await, new);
    assert_eq!(w.read(first, 0..old.len() as u64).await, old);
    assert_ne!(first, second);
}

#[tokio::test]
async fn an_ambiguous_upload_that_cannot_be_verified_is_not_counted() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let account = w.accounts(host)[0];
    // The object is stored, the reply is lost, and reading it back returns
    // damaged bytes: the shard must not count as stored.
    w.faults[&account].lose_put_replies(1);
    w.faults[&account].set_corrupt_reads(true);
    let (cause, cleanup) = aborted_cause(w.write(&[host], &data(MIB, 18)).await.unwrap_err());
    let PoolError::NoCompleteHost { failures, .. } = cause else {
        panic!("{cause:?}")
    };
    assert!(
        failures
            .iter()
            .any(|f| f.account == account && f.state == ShardState::Planned),
        "{failures:?}"
    );
    assert_eq!(cleanup.unwrap().remaining, 0);
    assert_eq!(w.stored_objects(), 0);
}

/// ADR 0012 G4: retrying after an ambiguous put that `head` cannot find is
/// safe only if the backend promises settled absence. A consistent listing
/// (G5) is not that promise.
#[tokio::test]
async fn an_unfound_ambiguous_upload_is_retried_only_under_settled_absence() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let account = w.accounts(host)[1];
    let mut claims = Capabilities::new(Limit::Finite(256 * MIB));
    claims.read_after_write = true;
    claims.consistent_listing = true;
    w.faults[&account].set_capabilities(Some(claims));
    w.faults[&account].fail_puts_before_store(1);
    let (cause, cleanup) = aborted_cause(w.write(&[host], &data(MIB, 19)).await.unwrap_err());
    let PoolError::NoCompleteHost { failures, .. } = cause else {
        panic!("{cause:?}")
    };
    assert!(
        failures.iter().any(|f| f.account == account
            && f.state == ShardState::Planned
            && matches!(f.error, Some(BackendError::UnknownOutcome))),
        "{failures:?}"
    );
    assert_eq!(cleanup.unwrap().remaining, 0);

    // The same fault with the claims localdisk really makes: retried, stored.
    w.faults[&account].set_capabilities(None);
    w.faults[&account].fail_puts_before_store(1);
    let bytes = data(MIB, 20);
    let mut body = &bytes[..];
    let staged = w
        .pool()
        .write(&[host], bytes.len() as u64, &mut body)
        .await
        .unwrap();
    assert!(staged.failures.is_empty(), "{:?}", staged.failures);
    assert!(staged.hosts[0].is_complete());

    // Every attempt fails so: absent, and the last attempt's cause is kept.
    w.faults[&account].fail_puts_before_store(2);
    let (cause, cleanup) = aborted_cause(w.write(&[host], &data(MIB, 22)).await.unwrap_err());
    let PoolError::NoCompleteHost { failures, .. } = cause else {
        panic!("{cause:?}")
    };
    assert!(
        failures.iter().any(|f| f.account == account
            && f.state == ShardState::Absent
            && matches!(f.error, Some(BackendError::UnknownOutcome))),
        "{failures:?}"
    );
    assert_eq!(cleanup.unwrap().remaining, 0);
}

/// G2: `AlreadyExists` is not "nothing stored". A put that stored its
/// shard and then reports the object as existing is reconciled by `head`,
/// verified, and counted, not recorded as absent and leaked.
#[tokio::test]
async fn an_upload_reported_as_already_existing_is_reconciled() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let accounts = w.accounts(host).to_vec();
    w.faults[&accounts[2]].report_existing_after_store(1);
    let bytes = data(MIB, 21);
    let mut body = &bytes[..];
    let staged = w
        .pool()
        .write(&[host], bytes.len() as u64, &mut body)
        .await
        .unwrap();
    assert!(staged.failures.is_empty(), "{:?}", staged.failures);
    assert!(staged.hosts[0].is_complete());
    w.pool()
        .commit(staged.version, &p("/e"), CommitPrecondition::Any)
        .await
        .unwrap();
    assert_eq!(w.read_path("/e").await, bytes);
}

#[tokio::test]
async fn ambiguous_uploads_are_reconciled_not_duplicated() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let accounts = w.accounts(host).to_vec();
    // Stored but the reply was lost: found by head, verified, kept.
    w.faults[&accounts[0]].lose_put_replies(2);
    // Failed before storing with an ambiguous reply: absent, so retried.
    w.faults[&accounts[1]].fail_puts_before_store(1);
    let bytes = data(MIB + 3, 8);
    let mut body = &bytes[..];
    let staged = w
        .pool()
        .write(&[host], bytes.len() as u64, &mut body)
        .await
        .unwrap();
    assert!(staged.failures.is_empty(), "{:?}", staged.failures);
    assert!(staged.hosts[0].is_complete());
    w.pool()
        .commit(staged.version, &p("/a"), CommitPrecondition::Any)
        .await
        .unwrap();
    assert_eq!(w.read_path("/a").await, bytes);
}

#[tokio::test]
async fn wrong_body_lengths_abort_and_leave_nothing_behind() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let bytes = data(MIB + 100, 10);
    for (declared, expect_short) in [
        (bytes.len() as u64 + 1, true),
        (bytes.len() as u64 - 1, false),
    ] {
        let mut body = &bytes[..];
        let error = w
            .pool()
            .write(&[host], declared, &mut body)
            .await
            .unwrap_err();
        let (cause, cleanup) = aborted_cause(error);
        if expect_short {
            assert!(matches!(cause, PoolError::BodyTooShort { .. }), "{cause:?}");
        } else {
            assert!(matches!(cause, PoolError::BodyTooLong { .. }), "{cause:?}");
        }
        assert_eq!(cleanup.unwrap().remaining, 0);
    }
    let mut body: &[u8] = b"x";
    let (cause, _) = aborted_cause(w.pool().write(&[host], 0, &mut body).await.unwrap_err());
    assert!(matches!(cause, PoolError::BodyTooLong { expected: 0 }));
    assert_eq!(w.stored_objects(), 0);
    assert_eq!(w.reserved_rows().await, 0);
    assert_eq!(count_files(&w.staging_dir()), 0);
}

#[tokio::test]
async fn undersized_hosts_are_refused_before_anything_is_recorded() {
    let mut w = World::new().await;
    let four = w.host("four", 4).await;
    let two = w.host("two", 2).await;
    w.open_small().await;
    let error = w.write(&[four, two], &data(MIB, 1)).await.unwrap_err();
    let PoolError::NoHostPlaced { plans } = error else {
        panic!("{error:?}")
    };
    assert_eq!(plans.len(), 2);
    let pool = raw_pool(&w.metadata_path()).await;
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(versions, 0);
    // A small file needs only three accounts: the four-account host takes it.
    let small = data(1000, 2);
    w.put_file("/s", &[four, two], &small).await;
    assert_eq!(w.read_path("/s").await, small);
}

#[tokio::test]
async fn commit_checks_preconditions_and_settles_capacity() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    w.put_file("/x", &[host], b"existing").await;
    let bytes = data(MIB, 11);
    let version = w.write(&[host], &bytes).await.unwrap();
    assert!(w.reserved_rows().await > 0);
    let error = w
        .pool()
        .commit(version, &p("/x"), CommitPrecondition::MustNotExist)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        PoolError::Namespace(NamespaceError::PreconditionFailed { .. })
    ));
    // Still staged and still reserved: the caller decides.
    assert!(w.reserved_rows().await > 0);
    let mut out = Vec::new();
    assert!(matches!(
        w.pool().read(version, 0..1, &mut out).await,
        Err(PoolError::NotReadable {
            state: VersionState::Staged,
            ..
        })
    ));
    let ledger = CapacityLedger::new(&w.pool.store);
    let before: u64 = ledger
        .candidates(host, &Default::default())
        .await
        .unwrap()
        .iter()
        .map(|c| c.capacity.unwrap().bytes.used)
        .sum();
    w.pool()
        .commit(version, &p("/y"), CommitPrecondition::MustNotExist)
        .await
        .unwrap();
    let candidates = ledger.candidates(host, &Default::default()).await.unwrap();
    let after: u64 = candidates
        .iter()
        .map(|c| c.capacity.unwrap().bytes.used)
        .sum();
    let stored: u64 = w
        .pool()
        .host_copies(version)
        .await
        .unwrap()
        .iter()
        .map(|c| c.stored)
        .sum();
    assert_eq!(stored, 5 * 4, "four stripes of 3+2");
    assert!(after > before);
    assert!(candidates.iter().all(|c| c.reserved_bytes == 0));
    assert_eq!(w.reserved_rows().await, 0);
    assert!(matches!(
        w.pool()
            .commit(version, &p("/z"), CommitPrecondition::Any)
            .await,
        Err(PoolError::Namespace(
            NamespaceError::VersionNotStaged { .. }
        ))
    ));
}

#[tokio::test]
async fn a_crash_before_commit_is_recovered_on_restart() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let old = data(MIB + 1, 12);
    w.put_file("/f", &[host], &old).await;
    let objects = w.stored_objects();
    // Uploaded but never committed: the process stops here.
    let staged = w.write(&[host], &data(MIB + 2, 13)).await.unwrap();
    assert!(w.stored_objects() > objects);

    let mut w = w.restart().await;
    let report = w.open_small().await;
    assert_eq!(report.abandoned, [staged]);
    assert_eq!(report.cleanup.remaining, 0);
    assert_eq!(w.stored_objects(), objects);
    assert_eq!(w.reserved_rows().await, 0);
    assert_eq!(w.read_path("/f").await, old);
    let version = w.pool.ns.file_version(staged).await.unwrap();
    assert_eq!(version.state, VersionState::Abandoned);
}

#[tokio::test]
async fn a_cancelled_write_leaves_intent_that_recovery_cleans_up() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open(PoolOptions {
        frames_per_stripe: Some(SMALL_STRIPES),
        parallel_transfers: 5,
        ..PoolOptions::default()
    })
    .await;
    let slow = w.accounts(host)[3];
    // Every request to this account waits for a fake clock that never moves.
    w.faults[&slow].set_latency(Duration::from_secs(3600));
    let bytes = data(MIB + 4, 14);
    let mut body = &bytes[..];
    let hosts = [host];
    let write = w.pool().write(&hosts, bytes.len() as u64, &mut body);
    let staged_files = async {
        // Wait until the stalled stripe's other shards are uploaded.
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if w.stored_objects() >= 4 {
                break count_files(&w.staging_dir());
            }
        }
    };
    let staged_files = tokio::select! {
        n = staged_files => n,
        result = write => panic!("write finished early: {result:?}"),
    };
    // Staging held exactly one stripe's five objects, nothing more.
    assert_eq!(staged_files, 5);
    assert!(w.stored_objects() >= 4);

    let mut w = w.restart().await;
    let report = w.open_small().await;
    assert_eq!(report.abandoned.len(), 1);
    assert_eq!(report.cleanup.remaining, 0);
    assert_eq!(
        w.stored_objects(),
        0,
        "every possibly created object deleted"
    );
    assert_eq!(count_files(&w.staging_dir()), 0);
    assert_eq!(w.reserved_rows().await, 0);
}

/// The same dropped write, cleaned up while the pool stays open.
#[tokio::test]
async fn a_dropped_write_is_abandoned_without_a_restart() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open(PoolOptions {
        frames_per_stripe: Some(SMALL_STRIPES),
        parallel_transfers: 5,
        ..PoolOptions::default()
    })
    .await;
    let kept = data(5000, 3);
    w.put_file("/kept", &[host], &kept).await;
    let objects_before = w.stored_objects();
    let slow = w.accounts(host)[3];
    w.faults[&slow].set_latency(Duration::from_secs(3600));
    let bytes = data(MIB + 4, 15);
    let mut body = &bytes[..];
    let hosts = [host];
    let write = w.pool().write(&hosts, bytes.len() as u64, &mut body);
    let uploading = async {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if w.stored_objects() >= objects_before + 4 {
                break;
            }
        }
    };
    tokio::select! {
        () = uploading => {}
        result = write => panic!("write finished early: {result:?}"),
    }
    assert_eq!(count_files(&w.staging_dir()), 5);
    w.faults[&slow].set_latency(Duration::ZERO);

    let handed_over = tokio::time::timeout(Duration::from_secs(5), w.pool().dropped_handed_over());
    assert!(
        handed_over.await.is_ok(),
        "the dropped write was not handed over"
    );
    let report = w.pool().abandon_dropped().await.unwrap();
    assert_eq!(report.remaining, 0);
    assert_eq!(w.version_states().await, (0, 1, 1));
    assert_eq!(w.stored_objects(), objects_before);
    assert_eq!(count_files(&w.staging_dir()), 0);
    assert_eq!(w.reserved_rows().await, 0);
    assert_eq!(w.read_path("/kept").await, kept);
    // Nothing is handed over twice.
    assert_eq!(
        w.pool().abandon_dropped().await.unwrap(),
        CleanupReport::default()
    );
}

/// A guard dropped after its version was committed, or dropped again after
/// the version was abandoned, changes nothing.
#[tokio::test]
async fn a_guard_never_abandons_a_committed_version() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let bytes = data(3000, 4);
    let version = w.write(&[host], &bytes).await.unwrap();
    let guard = w.pool().guard_staged(version);
    w.pool()
        .commit(version, &p("/f"), CommitPrecondition::Any)
        .await
        .unwrap();
    drop(guard);
    let objects = w.stored_objects();
    assert_eq!(
        w.pool().abandon_dropped().await.unwrap(),
        CleanupReport::default()
    );
    assert_eq!(w.version_states().await, (0, 1, 0));
    assert_eq!(w.stored_objects(), objects);
    assert_eq!(w.read_path("/f").await, bytes);

    // Abandoned by its writer, then handed over by a guard as well.
    let other = w.write(&[host], &bytes).await.unwrap();
    let guard = w.pool().guard_staged(other);
    w.pool().abandon(other).await.unwrap();
    drop(guard);
    assert_eq!(w.pool().abandon_dropped().await.unwrap().removed, 0);
    assert_eq!(w.stored_objects(), objects);

    // Disarmed after the commit: nothing is handed over. The wake-up of the
    // last guard is still pending; take it first.
    tokio::time::timeout(Duration::from_secs(5), w.pool().dropped_handed_over())
        .await
        .expect("the last guard handed its version over");
    let third = w.write(&[host], &bytes).await.unwrap();
    let guard = w.pool().guard_staged(third);
    w.pool()
        .commit(third, &p("/g"), CommitPrecondition::Any)
        .await
        .unwrap();
    guard.disarm();
    let handed_over =
        tokio::time::timeout(Duration::from_millis(100), w.pool().dropped_handed_over());
    assert!(handed_over.await.is_err());
}

/// What a PUT does after its upload: guard the version, then commit. The
/// commit is dropped while it waits for SQLite's write lock, as a handler is
/// when its client goes away during the final transaction. The guard hands
/// the version over, and nothing of it stays.
#[tokio::test]
async fn a_commit_dropped_while_it_waits_leaves_its_version_to_the_cleanup() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let bytes = data(3000, 5);
    let version = w.write(&[host], &bytes).await.unwrap();
    let guard = w.pool().guard_staged(version);

    // Another writer holds SQLite's write lock.
    let raw = raw_pool(&w.metadata_path()).await;
    let mut holder = raw.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let path = p("/f");
    let commit = w.pool().commit(version, &path, CommitPrecondition::Any);
    let waited = tokio::time::timeout(Duration::from_millis(300), commit).await;
    assert!(waited.is_err(), "the commit did not wait for the lock");
    drop(guard);
    sqlx::query("ROLLBACK").execute(&mut *holder).await.unwrap();
    drop(holder);
    raw.close().await;

    let report = w.pool().abandon_dropped().await.unwrap();
    assert_eq!(report.remaining, 0);
    assert_eq!(w.version_states().await, (0, 0, 1));
    assert_eq!(w.stored_objects(), 0);
    assert_eq!(w.reserved_rows().await, 0);
    assert!(w.names("/").await.is_empty());
    // The writer connection works after the dropped transaction.
    w.put_file("/g", &[host], &bytes).await;
    assert_eq!(w.read_path("/g").await, bytes);
}

#[tokio::test]
async fn cleanup_waits_for_unreachable_accounts_and_finishes_later() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let version = w.write(&[host], &data(MIB + 5, 15)).await.unwrap();
    let down = w.accounts(host)[0];
    w.faults[&down].set(Condition::Unavailable, None);
    let report = w.pool().abandon(version).await.unwrap();
    assert!(report.remaining > 0);
    assert!(
        w.reserved_rows().await > 0,
        "space stays counted while objects may exist"
    );
    w.faults[&down].clear(Condition::Unavailable);
    let report = w.pool().cleanup_abandoned().await.unwrap();
    assert_eq!(report.remaining, 0);
    assert!(report.removed > 0);
    assert_eq!(w.stored_objects(), 0);
    assert_eq!(w.reserved_rows().await, 0);
    let states: Vec<String> = w
        .shard_rows(version)
        .await
        .into_iter()
        .map(|r| r.5)
        .collect();
    assert!(states.iter().all(|s| s == "absent"));
}

#[tokio::test]
async fn unreadable_requests_are_refused() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    w.pool.ns.create_dir(&p("/d")).await.unwrap();
    let mut out = Vec::new();
    assert!(matches!(
        w.pool().read_path(&p("/d"), 0..0, &mut out).await,
        Err(PoolError::Namespace(NamespaceError::IsADirectory(_)))
    ));
    let empty = w.put_file("/e", &[host], b"").await;
    assert_eq!(w.pool().read(empty, 0..0, &mut out).await.unwrap(), 0);
    let staged = w.write(&[host], b"pending").await.unwrap();
    w.pool().abandon(staged).await.unwrap();
    assert!(matches!(
        w.pool().read(staged, 0..1, &mut out).await,
        Err(PoolError::NotReadable {
            state: VersionState::Abandoned,
            ..
        })
    ));
    // Metadata-only versions from the namespace API have no content.
    let bare = w.pool.ns.stage_version(10).await.unwrap();
    w.pool
        .ns
        .commit_version(bare.id, &p("/bare"), CommitPrecondition::Any)
        .await
        .unwrap();
    assert!(matches!(
        w.pool().read(bare.id, 0..10, &mut out).await,
        Err(PoolError::NoContent(_))
    ));

    // Another data key cannot read this version.
    let version = w.put_file("/k", &[host], b"secret").await;
    let mut w = w.restart().await;
    w.key_id = 2;
    w.open_small().await;
    assert!(matches!(
        w.pool().read(version, 0..6, &mut out).await,
        Err(PoolError::KeyUnavailable(1))
    ));
    assert!(out.is_empty());
}

#[tokio::test]
async fn a_store_hosts_one_pool_and_options_are_checked() {
    let mut w = World::new().await;
    w.host("h", 5).await;
    w.open_small().await;
    let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
    assert!(matches!(
        Pool::open(
            &w.pool.store,
            keys,
            BackendSet::new(),
            PoolOptions::default()
        )
        .await,
        Err(PoolError::AlreadyOpen)
    ));
    let w = w.restart().await;
    let defaults = PoolOptions::default();
    let invalid = [
        PoolOptions {
            parallel_transfers: 0,
            ..defaults
        },
        PoolOptions {
            parallel_transfers: 65,
            ..defaults
        },
        PoolOptions {
            read_window_frames: 0,
            ..defaults
        },
        PoolOptions {
            read_window_frames: 257,
            ..defaults
        },
        PoolOptions {
            read_ahead: 0,
            ..defaults
        },
        PoolOptions {
            read_ahead: 17,
            ..defaults
        },
    ];
    for options in invalid {
        let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
        assert!(matches!(
            Pool::open(&w.pool.store, keys, BackendSet::new(), options).await,
            Err(PoolError::InvalidOption(_))
        ));
    }
}

#[tokio::test]
async fn database_backstops_guard_content_and_acknowledgement() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    let other = w.host("other", 5).await;
    w.open_small().await;
    let committed = w.put_file("/done", &[host], &data(MIB, 16)).await;
    let staged = w.write(&[host], &data(MIB, 17)).await.unwrap();
    let pool = raw_pool(&w.metadata_path()).await;
    // Make the staged version incomplete on its only host.
    sqlx::query(
        "UPDATE shard_objects SET state = 'absent' \
         WHERE version_id = ? AND stripe = 0 AND shard_index = 0",
    )
    .bind(staged.get())
    .execute(&pool)
    .await
    .unwrap();
    let account = w.accounts(host)[0].get();
    for (sql, bind) in [
        // Commit without a complete host, through the namespace API.
        (
            "UPDATE file_versions SET state = 'committed', node_id = 1, committed_at_ms = 0 WHERE id = ?1",
            staged.get(),
        ),
        // A committed version gains no new shards or stored copies.
        (
            "INSERT INTO shard_objects VALUES (?1, 1, 99, 0, 1, 'x', 10, 'planned', NULL, 0, 0, NULL, NULL)",
            committed.get(),
        ),
        (
            "UPDATE shard_objects SET state = 'planned' WHERE version_id = ?1",
            committed.get(),
        ),
        (
            "UPDATE shard_objects SET state = 'stored' WHERE version_id = ?1 AND state = 'absent'",
            staged.get(),
        ),
        (
            "UPDATE shard_objects SET object_name = 'other' WHERE version_id = ?1",
            committed.get(),
        ),
        (
            "DELETE FROM shard_objects WHERE version_id = ?1",
            committed.get(),
        ),
        (
            "UPDATE version_content SET salt = zeroblob(32) WHERE version_id = ?1",
            committed.get(),
        ),
        (
            "DELETE FROM version_content WHERE version_id = ?1",
            committed.get(),
        ),
        (
            "UPDATE pool_identity SET pool_id = zeroblob(16) WHERE singleton = ?1",
            1,
        ),
        ("DELETE FROM pool_identity WHERE singleton = ?1", 1),
    ] {
        let result = sqlx::query(sql).bind(bind).execute(&pool).await;
        assert!(result.is_err(), "{sql}");
    }
    sqlx::query(
        "INSERT INTO shard_objects VALUES (?1, ?2, 500, 0, ?3, 'z0', 10, 'planned', NULL, 0, 0, NULL, NULL)",
    )
    .bind(staged.get())
    .bind(host.get())
    .bind(account)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        sqlx::query(
            "INSERT INTO shard_objects VALUES (?1, ?2, 500, 1, ?3, 'z1', 10, 'planned', NULL, 0, 0, NULL, NULL)"
        )
        .bind(staged.get())
        .bind(host.get())
        .bind(account)
        .execute(&pool)
        .await
        .is_err(),
        "two indexes of a stripe on one account"
    );
    let foreign = w.accounts(other)[0].get();
    assert!(
        sqlx::query(
            "INSERT INTO shard_objects VALUES (?1, ?2, 501, 0, ?3, 'f0', 10, 'planned', NULL, 0, 0, NULL, NULL)"
        )
        .bind(staged.get())
        .bind(host.get())
        .bind(foreign)
        .execute(&pool)
        .await
        .is_err(),
        "an account of another host"
    );
    pool.close().await;
    assert!(matches!(
        w.pool
            .ns
            .commit_version(staged, &p("/x"), CommitPrecondition::Any)
            .await,
        Err(NamespaceError::Database(_))
    ));
    assert!(matches!(
        w.pool()
            .commit(staged, &p("/x"), CommitPrecondition::Any)
            .await,
        Err(PoolError::NoCompleteHost { .. })
    ));
}

// ---------------------------------------------------------------- server-side copy (M3-2)

impl World {
    async fn copy(
        &self,
        from: &str,
        to: &str,
        mode: MoveMode,
        depth: CopyDepth,
        hosts: &[HostId],
    ) -> Result<cloude_pool::storage::pool::CopyOutcome, PoolError> {
        self.pool()
            .copy(&p(from), &p(to), mode, depth, hosts, &Actor::system())
            .await
    }

    /// Versions by state: (staged, committed, abandoned).
    async fn version_states(&self) -> (i64, i64, i64) {
        let pool = raw_pool(&self.metadata_path()).await;
        let counts = sqlx::query_as(
            "SELECT COALESCE(SUM(state = 'staged'), 0), COALESCE(SUM(state = 'committed'), 0), \
             COALESCE(SUM(state = 'abandoned'), 0) FROM file_versions",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        counts
    }

    async fn names(&self, path: &str) -> Vec<String> {
        common::names(&self.pool.ns, path).await
    }
}

#[tokio::test]
async fn a_copied_file_is_a_new_version_with_its_own_objects() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    let b = w.host("b", 5).await;
    w.open_small().await;
    let bytes = data(300 * KIB + 7, 41);
    let source = w.put_file("/src.bin", &[a], &bytes).await;

    let outcome = w
        .copy(
            "/src.bin",
            "/dst.bin",
            MoveMode::NoReplace,
            CopyDepth::Infinity,
            &[a, b],
        )
        .await
        .unwrap();
    assert!(!outcome.replaced);
    assert_eq!((outcome.directories, outcome.files), (0, 1));
    assert_eq!(outcome.bytes, bytes.len() as u64);
    let copy = outcome.node.current_version.unwrap();
    assert_ne!(copy, source);
    assert_ne!(
        outcome.node.etag,
        w.pool.ns.stat(&p("/src.bin")).await.unwrap().etag
    );
    assert_eq!(w.read_path("/dst.bin").await, bytes);
    assert_eq!(w.read_path("/src.bin").await, bytes);

    // New objects on the hosts the copy asked for; nothing shared.
    let source_names: std::collections::HashSet<_> = w
        .shard_rows(source)
        .await
        .into_iter()
        .map(|r| r.4)
        .collect();
    let copy_rows = w.shard_rows(copy).await;
    assert!(copy_rows.iter().all(|r| !source_names.contains(&r.4)));
    let copies = w.pool().host_copies(copy).await.unwrap();
    assert_eq!(copies.len(), 2);
    assert!(copies.iter().all(|c| c.is_complete()));
    assert_eq!(w.version_states().await, (0, 2, 0));
}

#[tokio::test]
async fn a_directory_copy_appears_complete_with_empty_members() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    w.open_small().await;
    let ns = &w.pool.ns;
    ns.create_dir(&p("/t")).await.unwrap();
    ns.create_dir(&p("/t/sub")).await.unwrap();
    ns.create_dir(&p("/t/empty")).await.unwrap();
    let one = data(100 * KIB, 1);
    let three = data(70 * KIB, 3);
    w.put_file("/t/one", &[a], &one).await;
    w.put_file("/t/sub/zero", &[a], &[]).await;
    w.put_file("/t/sub/Three", &[a], &three).await;

    let outcome = w
        .copy("/t", "/u", MoveMode::NoReplace, CopyDepth::Infinity, &[a])
        .await
        .unwrap();
    assert_eq!((outcome.directories, outcome.files), (3, 3));
    assert_eq!(outcome.bytes, (100 + 70) * KIB);
    assert_eq!(w.names("/u").await, ["empty", "one", "sub"]);
    assert_eq!(w.names("/u/sub").await, ["Three", "zero"]);
    assert!(w.names("/u/empty").await.is_empty());
    assert_eq!(w.read_path("/u/one").await, one);
    assert_eq!(w.read_path("/u/sub/Three").await, three);
    assert_eq!(
        w.pool.ns.stat(&p("/u/sub/zero")).await.unwrap().size_bytes,
        Some(0)
    );
    assert_eq!(w.names("/t/sub").await, ["Three", "zero"]);

    // Depth 0 copies the directory without its members.
    let shallow = w
        .copy("/t", "/z", MoveMode::NoReplace, CopyDepth::Zero, &[a])
        .await
        .unwrap();
    assert_eq!((shallow.directories, shallow.files), (1, 0));
    assert!(w.names("/z").await.is_empty());
}

/// A pinned copy (`If-Match` on COPY) checks its pin in the transaction
/// that takes the snapshot: a stale pin fails before anything is staged or
/// uploaded, and a pin that holds copies exactly the pinned version, even
/// if the source is replaced while the copy transfers.
#[tokio::test]
async fn a_pinned_copy_fails_early_or_copies_the_pinned_version() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    w.open_small().await;
    let first = data(200 * KIB + 3, 51);
    w.put_file("/src", &[a], &first).await;
    let seen = NodePin::of(&w.pool.ns.stat(&p("/src")).await.unwrap());
    let second = data(90 * KIB, 52);
    w.put_file("/src", &[a], &second).await;
    let objects = w.stored_objects();
    let states = w.version_states().await;

    // Stale: the source has a newer version than the one pinned.
    let stale = w
        .pool()
        .copy_checked(
            &p("/src"),
            &p("/dst"),
            MoveMode::NoReplace,
            CopyDepth::Infinity,
            Some(seen),
            &[a],
            &Actor::system(),
        )
        .await;
    assert!(
        matches!(
            stale,
            Err(PoolError::Namespace(
                NamespaceError::PreconditionFailed { .. }
            ))
        ),
        "{stale:?}"
    );
    assert_eq!(w.stored_objects(), objects, "nothing uploaded");
    assert_eq!(w.version_states().await, states, "nothing staged");
    assert!(w.names("/").await == ["src"]);

    // Holds: the source is replaced while the copy waits on the backends.
    let current = NodePin::of(&w.pool.ns.stat(&p("/src")).await.unwrap());
    for account in w.accounts(a).to_vec() {
        w.faults[&account].set_latency(Duration::from_secs(60));
    }
    let hosts = [a];
    let actor = Actor::system();
    let (from, to) = (p("/src"), p("/dst"));
    let copy = w.pool().copy_checked(
        &from,
        &to,
        MoveMode::NoReplace,
        CopyDepth::Infinity,
        Some(current),
        &hosts,
        &actor,
    );
    let replace = async {
        // The copy has taken its snapshot once it staged its version.
        while w.version_states().await.0 == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let version = w.pool.ns.stage_version(1).await.unwrap();
        w.pool
            .ns
            .commit_version(version.id, &p("/src"), CommitPrecondition::Any)
            .await
            .unwrap();
        for account in w.accounts(a).to_vec() {
            w.faults[&account].set_latency(Duration::ZERO);
        }
        w.clock.advance(Duration::from_secs(60));
    };
    let (outcome, ()) = tokio::join!(copy, replace);
    let outcome = outcome.unwrap();
    assert_ne!(
        w.pool.ns.stat(&p("/src")).await.unwrap().current_version,
        current.version,
        "the source was replaced during the copy"
    );
    assert_eq!(outcome.bytes, second.len() as u64);
    assert_eq!(w.read_path("/dst").await, second);
}

#[tokio::test]
async fn copy_replaces_only_when_allowed_and_never_into_itself() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    w.open_small().await;
    let ns = &w.pool.ns;
    ns.create_dir(&p("/t")).await.unwrap();
    ns.create_dir(&p("/t/sub")).await.unwrap();
    let new = data(10 * KIB, 5);
    w.put_file("/t/f", &[a], &new).await;
    ns.create_dir(&p("/u")).await.unwrap();
    w.put_file("/u/old", &[a], &data(5 * KIB, 6)).await;
    let before = w.version_states().await;

    // Refused before any transfer: no version is even staged.
    for (from, to, mode, expected) in [
        ("/t", "/u", MoveMode::NoReplace, "exists"),
        ("/t", "/U", MoveMode::NoReplace, "spelling"),
        ("/t", "/U", MoveMode::Replace, "spelling"),
        ("/t/f", "/u", MoveMode::ReplaceFile, "exists"),
        ("/t", "/t", MoveMode::NoReplace, "exists"),
        ("/t", "/t", MoveMode::Replace, "contains"),
        ("/t/sub", "/t", MoveMode::Replace, "contains"),
        ("/t", "/t/sub/t", MoveMode::NoReplace, "self"),
        ("/t", "/missing/t", MoveMode::NoReplace, "missing"),
        ("/missing", "/x", MoveMode::NoReplace, "missing"),
    ] {
        let result = w.copy(from, to, mode, CopyDepth::Infinity, &[a]).await;
        let ok = matches!(
            (&result, expected),
            (
                Err(PoolError::Namespace(NamespaceError::AlreadyExists(_))),
                "exists"
            ) | (
                Err(PoolError::Namespace(
                    NamespaceError::DestinationContainsSource { .. }
                )),
                "contains",
            ) | (
                Err(PoolError::Namespace(NamespaceError::MoveIntoSelf { .. })),
                "self"
            ) | (
                Err(PoolError::Namespace(NamespaceError::NotFound(_))),
                "missing"
            ) | (
                Err(PoolError::Namespace(
                    NamespaceError::SpellingConflict { .. }
                )),
                "spelling"
            )
        );
        assert!(ok, "{from} -> {to} {mode:?}: {result:?}");
    }
    assert_eq!(w.version_states().await, before);

    let outcome = w
        .copy("/t", "/u", MoveMode::Replace, CopyDepth::Infinity, &[a])
        .await
        .unwrap();
    assert!(outcome.replaced);
    assert_eq!(w.names("/u").await, ["f", "sub"]);
    assert_eq!(w.read_path("/u/f").await, new);
    // A file replaces a directory too.
    w.copy("/t/f", "/u", MoveMode::Replace, CopyDepth::Infinity, &[a])
        .await
        .unwrap();
    assert_eq!(w.read_path("/u").await, new);
}

#[tokio::test]
async fn a_failed_copy_publishes_nothing_and_abandons_what_it_staged() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    let b = w.host("b", 5).await;
    w.open_small().await;
    let ns = &w.pool.ns;
    ns.create_dir(&p("/t")).await.unwrap();
    w.put_file("/t/a-first", &[a], &data(50 * KIB, 7)).await;
    let broken = w.put_file("/t/b-second", &[a], &data(50 * KIB, 8)).await;
    // Three of five indexes of the second file are lost: it cannot be read.
    for (_, index, _, account, name, _) in w.shard_rows(broken).await {
        if index < 3 {
            std::fs::remove_file(w.object_file(account, &name)).unwrap();
        }
    }
    let objects_before = w.stored_objects();

    let result = w
        .copy("/t", "/u", MoveMode::NoReplace, CopyDepth::Infinity, &[b])
        .await;
    assert!(
        matches!(result, Err(PoolError::NotEnoughShards { .. })),
        "{result:?}"
    );
    assert!(matches!(
        w.pool.ns.stat(&p("/u")).await,
        Err(NamespaceError::NotFound(_))
    ));
    // The first file's copy was staged, then abandoned and deleted.
    let (staged, _, abandoned) = w.version_states().await;
    assert_eq!(staged, 0);
    assert!(abandoned >= 1, "{abandoned}");
    assert_eq!(w.stored_objects(), objects_before);
    assert_eq!(w.reserved_rows().await, 0);
}

/// M4-2: where a version's shards are. A complete host, a partial host
/// with a failed shard, and a host too small to be placed on at all.
#[tokio::test]
async fn placement_counts_complete_partial_and_unplaced_hosts() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    let b = w.host("b", 5).await;
    let small = w.host("small", 2).await;
    w.open_small().await;
    // Every attempt at one of b's shards fails for good.
    let failing = w.accounts(b)[2];
    w.faults[&failing].fail_puts_before_store(2);
    let bytes = data(MIB, 30);
    let version = w.put_file("/f", &[a, b, small], &bytes).await;
    let placement = w.pool().placement(version).await.unwrap().unwrap();
    assert_eq!((placement.data_shards, placement.total_shards), (3, 5));
    let expected = placement.stripes * 5;
    let on = |host: HostId| placement.accounts.iter().filter(move |s| s.host == host);
    let stored = |host| on(host).map(|s| s.stored).sum::<u64>();
    assert_eq!(stored(a), expected);
    assert_eq!(on(a).count(), 5);
    assert!(on(a).all(|s| s.available && s.unknown == 0 && s.absent == 0));
    assert_eq!(on(a).map(|s| s.indexes).fold(0, |m, i| m | i), 0b11111);
    let bytes_on_a: u64 = on(a).map(|s| s.stored_bytes).sum();
    assert!(bytes_on_a > MIB, "{bytes_on_a}");
    assert!(stored(b) < expected, "{placement:?}");
    assert!(
        on(b).any(|s| s.account == failing && s.absent >= 1),
        "{placement:?}"
    );
    assert_eq!(on(small).count(), 0, "an undersized host gets no rows");
    assert_eq!(placement.min_available_indexes, 5);

    // An empty file has no placement.
    let empty = w.put_file("/e", &[a], b"").await;
    assert_eq!(w.pool().placement(empty).await.unwrap(), None);
}

/// Shards on unavailable accounts are counted as stored but not readable
/// now: the weakest stripe's available indexes fall with each account away.
#[tokio::test]
async fn placement_protection_counts_only_available_accounts() {
    let mut w = World::new().await;
    let host = w.host("h", 5).await;
    w.open_small().await;
    let version = w.put_file("/f", &[host], &data(MIB, 31)).await;
    let accounts = w.accounts(host).to_vec();
    for (away, min) in [(0, 5), (2, 3), (3, 2)] {
        w = w.restart().await;
        w.open_without(
            PoolOptions {
                frames_per_stripe: Some(SMALL_STRIPES),
                ..PoolOptions::default()
            },
            &accounts[..away],
        )
        .await;
        let placement = w.pool().placement(version).await.unwrap().unwrap();
        assert_eq!(placement.min_available_indexes, min, "{away} away");
        let unavailable = placement.accounts.iter().filter(|s| !s.available).count();
        assert_eq!(unavailable, away);
        // Unavailable is not missing: every shard still counts as stored.
        let stored: u64 = placement.accounts.iter().map(|s| s.stored).sum();
        assert_eq!(stored, placement.stripes * 5);
    }
}
