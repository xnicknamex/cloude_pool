//! Restart persistence, migrations, snapshot/restore, and concurrency.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::metadata::{MetadataError, MetadataStore};
use cloude_pool::namespace::{MoveMode, Namespace, NamespaceError, VersionState};
use cloude_pool::state::StateLock;
use common::{TestPool, names, open_at, p, put_file};

#[tokio::test]
async fn namespace_survives_restart() {
    let t = TestPool::new().await;
    let photos = t.ns.create_dir(&p("/Photos")).await.unwrap();
    let empty = t.ns.create_dir(&p("/Photos/2024 empty")).await.unwrap();
    t.ns.create_dir(&p("/Deep")).await.unwrap();
    t.ns.create_dir(&p("/Deep/er")).await.unwrap();
    let nested_empty = t.ns.create_dir(&p("/Deep/er/est")).await.unwrap();
    let v1 = put_file(&t.ns, "/Photos/a.jpg", 100).await;
    let v2 = put_file(&t.ns, "/Photos/a.jpg", 200).await;
    t.ns.create_dir(&p("/tmp")).await.unwrap();
    t.ns.move_node(&p("/tmp"), &p("/Archive"), MoveMode::NoReplace)
        .await
        .unwrap();
    t.ns.create_dir(&p("/deleted")).await.unwrap();
    t.ns.delete(&p("/deleted")).await.unwrap();
    let staged = t.ns.stage_version(3).await.unwrap();

    let t = t.restart().await;

    assert_eq!(names(&t.ns, "/").await, ["Archive", "Deep", "Photos"]);
    assert_eq!(names(&t.ns, "/Photos").await, ["2024 empty", "a.jpg"]);
    assert_eq!(t.ns.stat(&p("/Photos")).await.unwrap().id, photos.id);
    let reopened_empty = t.ns.stat(&p("/Photos/2024 empty")).await.unwrap();
    assert_eq!(reopened_empty, empty);
    assert!(names(&t.ns, "/Photos/2024 empty").await.is_empty());
    assert_eq!(t.ns.stat(&p("/Deep/er/est")).await.unwrap(), nested_empty);

    let file = t.ns.stat(&p("/Photos/a.jpg")).await.unwrap();
    assert_eq!(file.id, v1.id);
    assert_eq!(file.current_version, v2.current_version);
    assert_eq!(file.size_bytes, Some(200));
    let retained =
        t.ns.file_version(v1.current_version.unwrap())
            .await
            .unwrap();
    assert_eq!(retained.state, VersionState::Committed);
    assert_eq!(
        t.ns.file_version(staged.id).await.unwrap().state,
        VersionState::Staged,
        "staged version persists but stays invisible"
    );
    assert!(matches!(
        t.ns.stat(&p("/deleted")).await,
        Err(NamespaceError::NotFound(_))
    ));
    // Constraints still hold after reopening.
    assert!(matches!(
        t.ns.create_dir(&p("/photos")).await,
        Err(NamespaceError::AlreadyExists(_))
    ));
    t.store.close().await;
}

#[tokio::test]
async fn ids_are_not_reused_across_restarts() {
    let t = TestPool::new().await;
    let first = t.ns.create_dir(&p("/x")).await.unwrap();
    t.ns.delete(&p("/x")).await.unwrap();
    let v = t.ns.stage_version(0).await.unwrap();
    t.ns.abandon_version(v.id).await.unwrap();
    let t = t.restart().await;
    let second = t.ns.create_dir(&p("/x")).await.unwrap();
    assert!(second.id > first.id);
    assert!(t.ns.stage_version(0).await.unwrap().id > v.id);
    t.store.close().await;
}

#[tokio::test]
async fn committed_state_persists_without_graceful_close() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    {
        let (store, ns) = open_at(state).await;
        ns.create_dir(&p("/kept")).await.unwrap();
        // Dropped without close(): only already-committed work may persist.
        drop(ns);
        drop(store);
    }
    let (store, ns) = open_at(state).await;
    assert_eq!(names(&ns, "/").await, ["kept"]);
    store.close().await;
}

#[tokio::test]
async fn reopening_applies_migrations_once() {
    let t = TestPool::new().await;
    assert_eq!(
        t.store.schema_version().await.unwrap(),
        common::schema::LATEST
    );
    let t = t.restart().await;
    assert_eq!(
        t.store.schema_version().await.unwrap(),
        common::schema::LATEST
    );
    let t = t.restart().await;
    // Exactly one root after repeated migrations.
    assert!(names(&t.ns, "/").await.is_empty());
    t.store.close().await;
}

#[tokio::test]
async fn snapshot_restores_into_a_fresh_state_directory() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/empty")).await.unwrap();
    t.ns.create_dir(&p("/a")).await.unwrap();
    t.ns.create_dir(&p("/a/b")).await.unwrap();
    let file = put_file(&t.ns, "/a/f", 9).await;

    let backup_dir = tempfile::tempdir().unwrap();
    let snapshot = backup_dir.path().join("namespace.snapshot.sqlite3");
    t.store.snapshot_to(&snapshot).await.unwrap();

    // Changes after the snapshot are not part of it.
    t.ns.create_dir(&p("/after-snapshot")).await.unwrap();
    t.ns.delete(&p("/empty")).await.unwrap();

    // Refuses to overwrite an existing file.
    assert!(matches!(
        t.store.snapshot_to(&snapshot).await,
        Err(MetadataError::SnapshotDestinationExists(_))
    ));

    // Restore: place the snapshot in a fresh state directory and open it.
    let restored_dir = tempfile::tempdir().unwrap();
    let config = Config::new(restored_dir.path()).unwrap();
    std::fs::copy(&snapshot, config.metadata_path()).unwrap();
    let lock = StateLock::acquire(&config).unwrap();
    let restored = MetadataStore::open(lock, ReadConnections::default())
        .await
        .unwrap();
    let ns = Namespace::new(&restored);
    assert_eq!(names(&ns, "/").await, ["a", "empty"]);
    assert_eq!(names(&ns, "/a").await, ["b", "f"]);
    assert!(names(&ns, "/empty").await.is_empty());
    assert_eq!(ns.stat(&p("/a/f")).await.unwrap(), file);
    assert_eq!(
        restored.schema_version().await.unwrap(),
        common::schema::LATEST
    );
    // The restored namespace is fully usable.
    ns.create_dir(&p("/a/b/new")).await.unwrap();
    restored.close().await;
    t.store.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_of_one_name_yield_exactly_one_directory() {
    for readers in [1, 4] {
        let t = TestPool::with_readers(ReadConnections::new(readers).unwrap()).await;
        let ns = Arc::new(t.ns.clone());
        let mut tasks = Vec::new();
        for i in 0..16 {
            let ns = Arc::clone(&ns);
            // Alternate spellings that share a comparison key.
            let path = if i % 2 == 0 { "/shared" } else { "/SHARED" };
            tasks.push(tokio::spawn(async move { ns.create_dir(&p(path)).await }));
        }
        let mut created = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => created += 1,
                Err(NamespaceError::AlreadyExists(_)) => {}
                Err(other) => panic!("readers {readers}: unexpected error {other:?}"),
            }
        }
        assert_eq!(created, 1, "readers {readers}");
        assert_eq!(names(&t.ns, "/").await.len(), 1);
        t.store.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cross_moves_cannot_create_a_cycle() {
    for readers in [1, 4] {
        for _ in 0..10 {
            let t = TestPool::with_readers(ReadConnections::new(readers).unwrap()).await;
            t.ns.create_dir(&p("/a")).await.unwrap();
            t.ns.create_dir(&p("/b")).await.unwrap();
            let (ns1, ns2) = (t.ns.clone(), t.ns.clone());
            let a_into_b = tokio::spawn(async move {
                ns1.move_node(&p("/a"), &p("/b/a"), MoveMode::NoReplace)
                    .await
            });
            let b_into_a = tokio::spawn(async move {
                ns2.move_node(&p("/b"), &p("/a/b"), MoveMode::NoReplace)
                    .await
            });
            let results = [a_into_b.await.unwrap(), b_into_a.await.unwrap()];
            let successes = results.iter().filter(|r| r.is_ok()).count();
            assert_eq!(
                successes, 1,
                "readers {readers}: one move wins: {results:?}"
            );
            for result in &results {
                if let Err(error) = result {
                    assert!(
                        matches!(
                            error,
                            NamespaceError::NotFound(_) | NamespaceError::MoveIntoSelf { .. }
                        ),
                        "readers {readers}: unexpected error {error:?}"
                    );
                }
            }
            // Still rooted and acyclic: one top-level entry containing the other.
            let top = names(&t.ns, "/").await;
            assert_eq!(top.len(), 1);
            let inner = names(&t.ns, &format!("/{}", top[0])).await;
            assert_eq!(inner.len(), 1);
            t.store.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_concurrent_operations_keep_the_tree_consistent() {
    // One writer, 8 reader connections, 64 concurrent mixed operations.
    let readers = ReadConnections::new(8).unwrap();
    let t = common::TestPool::with_readers(readers).await;
    for d in 0..8 {
        t.ns.create_dir(&p(&format!("/d{d}"))).await.unwrap();
    }
    let mut tasks = Vec::new();
    for i in 0..64u32 {
        let ns = t.ns.clone();
        tasks.push(tokio::spawn(async move {
            let dir = format!("/d{}", i % 8);
            match i % 4 {
                0 => ns.create_dir(&p(&format!("{dir}/n{i}"))).await.map(|_| ()),
                1 => {
                    let v = ns.stage_version(u64::from(i)).await?;
                    ns.commit_version(
                        v.id,
                        &p(&format!("{dir}/f{i}")),
                        cloude_pool::namespace::CommitPrecondition::Any,
                    )
                    .await
                    .map(|_| ())
                }
                2 => ns.list_dir(&p(&dir), None, 100).await.map(|_| ()),
                _ => ns
                    .move_node(
                        &p(&format!("/d{}", (i + 1) % 8)),
                        &p(&format!("{dir}/moved{i}")),
                        MoveMode::NoReplace,
                    )
                    .await
                    .map(|_| ()),
            }
        }));
    }
    for task in tasks {
        match task.await.unwrap() {
            Ok(())
            | Err(NamespaceError::NotFound(_))
            | Err(NamespaceError::MoveIntoSelf { .. })
            | Err(NamespaceError::NotADirectory(_)) => {}
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }
    let raw = common::raw_pool(&common::metadata_path(t.dir.path())).await;
    assert_eq!(common::orphan_count(&raw).await, 0);
    assert_eq!(common::integrity_check(&raw).await, "ok");
    // Every live non-root node is reachable from the root (no cycles).
    let live: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nodes WHERE deleted_at_ms IS NULL")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(common::live_subtree_size(&raw, 1).await, live);
    raw.close().await;
    t.store.close().await;
}

#[tokio::test]
async fn recursive_delete_survives_restart_without_resurrection() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/tree")).await.unwrap();
    t.ns.create_dir(&p("/tree/sub")).await.unwrap();
    t.ns.create_dir(&p("/tree/sub/empty")).await.unwrap();
    put_file(&t.ns, "/tree/sub/file", 4).await;
    t.ns.create_dir(&p("/other")).await.unwrap();
    t.ns.delete(&p("/tree")).await.unwrap();

    let t = t.restart().await;
    assert_eq!(names(&t.ns, "/").await, ["other"]);
    assert!(matches!(
        t.ns.stat(&p("/tree/sub/file")).await,
        Err(NamespaceError::NotFound(_))
    ));
    t.ns.create_dir(&p("/tree")).await.unwrap();
    assert!(names(&t.ns, "/tree").await.is_empty());
    t.store.close().await;
}

/// A database written by M1a (only migration 0001) gains the host and account
/// tables on open, keeping its namespace.
#[tokio::test]
async fn an_m1a_database_upgrades_in_place() {
    let state = tempfile::tempdir().unwrap();
    let first_only = tempfile::tempdir().unwrap();
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/migrations/0001_namespace.sql"),
        first_only.path().join("0001_namespace.sql"),
    )
    .unwrap();
    let path = common::metadata_path(state.path());
    {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::migrate::Migrator::new(first_only.path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) \
             VALUES (1, 'From M1a', 'from m1a', 'directory', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    let (store, ns) = open_at(state.path()).await;
    assert_eq!(
        store.schema_version().await.unwrap(),
        common::schema::LATEST
    );
    assert_eq!(names(&ns, "/").await, ["From M1a"]);
    let registry = cloude_pool::hosts::Registry::new(&store);
    assert!(registry.hosts().await.unwrap().is_empty());
    registry.create_host("first", "local").await.unwrap();
    store.close().await;
}

/// The database holds the password hash, credential verifiers, and every
/// file name; a snapshot of it is staged in plaintext for each backup.
#[cfg(unix)]
#[tokio::test]
async fn the_database_is_private_to_its_owner() {
    use cloude_pool::backup::{BackupOptions, Backups};
    use cloude_pool::keys::Keyring;
    use cloude_pool::storage::pool::{BackendSet, Pool, PoolOptions};
    use std::os::unix::fs::PermissionsExt;

    let mode = |path: &std::path::Path| {
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        mode & 0o777
    };
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/d")).await.unwrap();
    let database = common::metadata_path(t.dir.path());
    let wal = t.dir.path().join("metadata.sqlite3-wal");
    assert_eq!((mode(&database), mode(&wal)), (0o600, 0o600));

    // A database of an earlier version is tightened when it is opened.
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o644)).unwrap();
    let t = t.restart().await;
    assert_eq!(mode(&database), 0o600);
    assert_eq!(names(&t.ns, "/").await, ["d"]);

    // So are the directories that hold shards and snapshots for a while.
    let (keys, _) = Keyring::new(&t.store).initialize().await.unwrap();
    let set = BackendSet::new();
    Pool::open(&t.store, keys.clone(), set.clone(), PoolOptions::default())
        .await
        .unwrap();
    Backups::open(&t.store, keys, set, BackupOptions::default())
        .await
        .unwrap();
    for staging in ["staging", "backup-staging"] {
        assert_eq!(mode(&t.dir.path().join(staging)), 0o700, "{staging}");
    }
}
