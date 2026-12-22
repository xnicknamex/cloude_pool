//! Shared helpers for integration tests. Every test uses its own temporary
//! state directory; no network or live credentials are involved.

#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

pub mod mirror;
pub mod plugin;
pub mod schema;

use std::path::{Path, PathBuf};

use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::hosts::{Host, Registry};
use cloude_pool::metadata::MetadataStore;
use cloude_pool::namespace::{Actor, MirrorChoice, Namespace, NamespacePath};
use cloude_pool::state::StateLock;

pub struct TestPool {
    pub dir: tempfile::TempDir,
    pub store: MetadataStore,
    pub ns: Namespace,
}

impl TestPool {
    /// A fresh pool with the default number of read connections.
    pub async fn new() -> Self {
        Self::with_readers(ReadConnections::default()).await
    }

    pub async fn with_readers(readers: ReadConnections) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let (store, ns) = open_with(dir.path(), readers).await;
        Self { dir, store, ns }
    }

    /// Closes the store and opens it again from disk, like a daemon restart.
    pub async fn restart(self) -> Self {
        let Self { dir, store, .. } = self;
        let readers = store.read_connections();
        store.close().await;
        let (store, ns) = open_with(dir.path(), readers).await;
        Self { dir, store, ns }
    }
}

/// A new host that the whole pool is mirrored to, as after the owner
/// confirmed the offer on its page.
pub async fn target_host(store: &MetadataStore, label: &str) -> Host {
    let host = Registry::new(store)
        .create_host(label, "local")
        .await
        .expect("new host");
    Namespace::new(store)
        .set_mirror_choice(
            &NamespacePath::root(),
            host.id,
            Some(MirrorChoice::Include),
            &Actor::system(),
        )
        .await
        .expect("root include");
    host
}

pub fn metadata_path(state_dir: &Path) -> PathBuf {
    Config::new(state_dir)
        .expect("valid config")
        .metadata_path()
}

/// Locks `state_dir` and opens its store with default connection limits.
pub async fn open_at(state_dir: &Path) -> (MetadataStore, Namespace) {
    open_with(state_dir, ReadConnections::default()).await
}

/// Takes the state lock, waiting up to a second for it. Tests that start
/// the binary run beside this one, and a child process holds a copy of
/// every open file until it executes the binary, including the lock file
/// of a store that was just closed here.
pub async fn acquire(config: &Config) -> StateLock {
    for _ in 0..50 {
        match StateLock::acquire(config) {
            Err(cloude_pool::state::StateLockError::AlreadyLocked(_)) => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            result => return result.expect("state lock"),
        }
    }
    StateLock::acquire(config).expect("state lock")
}

pub async fn open_with(state_dir: &Path, readers: ReadConnections) -> (MetadataStore, Namespace) {
    let config = Config::new(state_dir).expect("valid config");
    let lock = acquire(&config).await;
    let store = MetadataStore::open(lock, readers)
        .await
        .expect("open store");
    let ns = Namespace::new(&store);
    (store, ns)
}

pub fn p(path: &str) -> NamespacePath {
    NamespacePath::parse(path).expect("valid test path")
}

/// Names of all entries in a directory, collected page by page.
pub async fn names(ns: &Namespace, path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let page = ns
            .list_dir(&p(path), cursor.as_ref(), 2)
            .await
            .expect("list");
        out.extend(page.entries.into_iter().map(|node| node.name));
        match page.next {
            Some(next) => cursor = Some(next),
            None => return out,
        }
    }
}

/// Stages and commits a file of `size` bytes at `path`.
pub async fn put_file(ns: &Namespace, path: &str, size: u64) -> cloude_pool::namespace::Node {
    let version = ns.stage_version(size).await.expect("stage");
    ns.commit_version(
        version.id,
        &p(path),
        cloude_pool::namespace::CommitPrecondition::Any,
    )
    .await
    .expect("commit")
}

/// A second, raw connection to the metadata file, for test setup and fault
/// injection that the public API deliberately does not offer.
pub async fn raw_pool(path: &Path) -> sqlx::SqlitePool {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(30));
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("raw pool")
}

/// Bulk-inserts a balanced tree below the live directory `parent_id` in one
/// transaction: `fanout` subdirectories per level for `depth` levels, and
/// `files_per_dir` files in every new directory. Returns (directories, files).
pub async fn bulk_tree(
    pool: &sqlx::SqlitePool,
    parent_id: i64,
    fanout: u32,
    depth: u32,
    files_per_dir: u32,
) -> (u64, u64) {
    let mut tx = pool.begin().await.expect("begin");
    let mut level = vec![parent_id];
    let (mut dirs, mut files) = (0u64, 0u64);
    for _ in 0..depth {
        let mut next = Vec::with_capacity(level.len() * fanout as usize);
        for &parent in &level {
            for i in 0..fanout {
                let name = format!("d{i}");
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) \
                     VALUES (?, ?, ?, 'directory', 0, 0) RETURNING id",
                )
                .bind(parent)
                .bind(&name)
                .bind(&name)
                .fetch_one(&mut *tx)
                .await
                .expect("insert dir");
                dirs += 1;
                for f in 0..files_per_dir {
                    let fname = format!("f{f}");
                    let version: i64 = sqlx::query_scalar(
                        "INSERT INTO file_versions (node_id, state, size_bytes, created_at_ms) \
                         VALUES (NULL, 'staged', 1, 0) RETURNING id",
                    )
                    .fetch_one(&mut *tx)
                    .await
                    .expect("insert version");
                    let file: i64 = sqlx::query_scalar(
                        "INSERT INTO nodes (parent_id, name, name_key, kind, current_version_id, \
                         created_at_ms, modified_at_ms) VALUES (?, ?, ?, 'file', ?, 0, 0) RETURNING id",
                    )
                    .bind(id)
                    .bind(&fname)
                    .bind(&fname)
                    .bind(version)
                    .fetch_one(&mut *tx)
                    .await
                    .expect("insert file");
                    sqlx::query(
                        "UPDATE file_versions SET state = 'committed', node_id = ?, committed_at_ms = 0 \
                         WHERE id = ?",
                    )
                    .bind(file)
                    .bind(version)
                    .execute(&mut *tx)
                    .await
                    .expect("commit version");
                    files += 1;
                }
                next.push(id);
            }
        }
        level = next;
    }
    tx.commit().await.expect("commit bulk tree");
    (dirs, files)
}

/// Live nodes whose parent is tombstoned or missing (must always be zero).
pub async fn orphan_count(pool: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes c LEFT JOIN nodes p ON p.id = c.parent_id \
         WHERE c.deleted_at_ms IS NULL AND c.parent_id IS NOT NULL \
         AND (p.id IS NULL OR p.deleted_at_ms IS NOT NULL)",
    )
    .fetch_one(pool)
    .await
    .expect("orphan query")
}

/// Number of live nodes in the subtree rooted at `root_id` (including it).
pub async fn live_subtree_size(pool: &sqlx::SqlitePool, root_id: i64) -> i64 {
    sqlx::query_scalar(
        "WITH RECURSIVE s(id) AS (SELECT id FROM nodes WHERE id = ? AND deleted_at_ms IS NULL \
         UNION ALL SELECT n.id FROM nodes n JOIN s ON n.parent_id = s.id \
         WHERE n.deleted_at_ms IS NULL) SELECT COUNT(*) FROM s",
    )
    .bind(root_id)
    .fetch_one(pool)
    .await
    .expect("subtree size")
}

/// `PRAGMA integrity_check` result ("ok" when the file is consistent).
pub async fn integrity_check(pool: &sqlx::SqlitePool) -> String {
    sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(pool)
        .await
        .expect("integrity_check")
}

/// Deterministic, incompressible test data.
pub fn data(len: u64, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}
