//! Migration 0008 on populated databases: what it keeps, what the new schema
//! refuses, and its failure and re-run behavior (ADR 0012 section 11).

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::path::Path;

use cloude_pool::backup::{BackupOptions, Backups};
use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::hosts::{Backend, HostId, LocalDiskConfig, Registry};
use cloude_pool::keys::Keyring;
use cloude_pool::metadata::{MetadataError, MetadataStore};
use cloude_pool::namespace::CommitPrecondition;
use cloude_pool::state::StateLock;
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolOptions};
use common::schema::{
    LATEST, SCRIPT_0008, Schema, downgrade_to_0007, recorded_version, rows, run, schema,
    schema_0007,
};
use common::{TestPool, data, metadata_path, p, raw_pool};

const FILE_LEN: u64 = 1_500_000;

/// A version 7 state directory: hosts of 5 and 3 accounts with capacity
/// observations, a committed and a staged file, a checkpoint on one account,
/// and an AUTOINCREMENT mark (13) above the highest account id (8).
struct Populated {
    state: tempfile::TempDir,
    _roots: tempfile::TempDir,
}

impl Populated {
    async fn new() -> Self {
        let roots = tempfile::tempdir().unwrap();
        let TestPool { dir, store, .. } = TestPool::new().await;
        let (keys, _) = Keyring::new(&store).initialize().await.unwrap();
        let five = add_host(&store, roots.path(), "five", 5).await;
        add_host(&store, roots.path(), "three", 3).await;
        {
            let registry = Registry::new(&store);
            let set = BackendSet::open_localdisk(&registry).await.unwrap();
            let (content, _) =
                Pool::open(&store, keys.clone(), set.clone(), PoolOptions::default())
                    .await
                    .unwrap();
            let bytes = data(FILE_LEN, 1);
            let version = content
                .write(&[five], FILE_LEN, &mut bytes.as_slice())
                .await
                .unwrap()
                .version;
            content
                .commit(version, &p("/kept.bin"), CommitPrecondition::Any)
                .await
                .unwrap();
            content
                .write(&[five], 1000, &mut data(1000, 2).as_slice())
                .await
                .unwrap();
            let (backups, _) = Backups::open(&store, keys, set, BackupOptions::default())
                .await
                .unwrap();
            let target = registry.accounts(five).await.unwrap()[0].id;
            backups.set_accounts(&[target]).await.unwrap();
            backups.backup_now().await.unwrap();
        }
        store.close().await;

        let raw = raw_pool(&metadata_path(dir.path())).await;
        run(
            &raw,
            "UPDATE sqlite_sequence SET seq = 13 WHERE name = 'accounts'",
        )
        .await
        .unwrap();
        raw.close().await;
        downgrade_to_0007(&metadata_path(dir.path())).await;
        Self {
            state: dir,
            _roots: roots,
        }
    }

    fn db(&self) -> std::path::PathBuf {
        metadata_path(self.state.path())
    }

    async fn dump(&self) -> Dump {
        let tables: Vec<String> = schema_0007()
            .await
            .into_iter()
            .filter(|(kind, name, _)| kind == "table" && name != "_sqlx_migrations")
            .map(|(_, name, _)| name)
            .collect();
        let raw = raw_pool(&self.db()).await;
        let dump = Dump {
            version: recorded_version(&raw).await,
            schema: schema(&raw).await,
            rows: rows(&raw, &tables).await,
        };
        raw.close().await;
        dump
    }

    /// Takes the later migrations 0009 to 0012 out again, so a comparison sees
    /// 0008's changes only.
    async fn without_later(&self) {
        let raw = raw_pool(&self.db()).await;
        common::schema::undo_after_0008(&raw).await;
        raw.close().await;
    }

    async fn open(&self) -> Result<MetadataStore, MetadataError> {
        let lock = StateLock::acquire(&Config::new(self.state.path()).unwrap()).unwrap();
        MetadataStore::open(lock, ReadConnections::default()).await
    }
}

#[derive(Debug, PartialEq)]
struct Dump {
    version: i64,
    schema: Schema,
    /// Of every table that exists at version 7.
    rows: Vec<(String, Vec<String>)>,
}

impl Dump {
    fn count(&self, table: &str) -> usize {
        self.rows.iter().find(|(t, _)| t == table).unwrap().1.len()
    }
}

async fn add_host(store: &MetadataStore, roots: &Path, label: &str, accounts: usize) -> HostId {
    let registry = Registry::new(store);
    let host = common::target_host(store, label).await;
    for i in 0..accounts {
        let root = roots.join(format!("{label}-{i}"));
        std::fs::create_dir(&root).unwrap();
        let mut config = LocalDiskConfig::new(root);
        config.quota_bytes = Some(1 << 30);
        config.max_objects = Some(100_000);
        config.max_object_bytes = Some(1 << 28);
        let account = registry
            .add_localdisk_account(host.id, &format!("a{i}"), config)
            .await
            .unwrap();
        let disk = registry.open_localdisk(&account).await.unwrap();
        CapacityLedger::new(store)
            .record(
                account.id,
                &disk.quota().await.unwrap(),
                &disk.capabilities(),
            )
            .await
            .unwrap();
    }
    host.id
}

/// Runs `sql`, which must fail with an error containing `reason`.
async fn refused(pool: &sqlx::SqlitePool, sql: &str, reason: &str) {
    let error = run(pool, sql).await.expect_err(sql).to_string();
    assert!(error.contains(reason), "{sql}: {error}");
}

fn plugin_account(label: &str, backend: &str) -> String {
    format!(
        "INSERT INTO accounts (host_id, label, label_key, backend, created_at_ms) \
         VALUES (1, '{label}', '{label}', '{backend}', 0)"
    )
}

/// The migrated schema is the old one, except for the relaxed CHECK on
/// `accounts` and the new objects.
fn assert_only_planned_changes(before: &Schema, after: &Schema) {
    for (kind, name, old) in before {
        let (_, _, new) = after
            .iter()
            .find(|(k, n, _)| k == kind && n == name)
            .unwrap_or_else(|| panic!("{kind} {name} is gone"));
        if (kind.as_str(), name.as_str()) != ("table", "accounts") {
            assert_eq!(new, old, "{kind} {name} changed");
            continue;
        }
        let start = new.find("    -- Coarse").unwrap();
        let end = new.find("    -- Localdisk simulation").unwrap();
        let mut undone = new.clone();
        undone.replace_range(
            start..end,
            "    backend TEXT NOT NULL CHECK (backend IN ('localdisk')),\n",
        );
        assert_eq!(
            undone.replace("CREATE TABLE \"accounts\"", "CREATE TABLE accounts"),
            *old
        );
    }
    let added: Vec<&str> = after
        .iter()
        .filter(|(k, n, _)| !before.iter().any(|(bk, bn, _)| bk == k && bn == n))
        .map(|(_, n, _)| n.as_str())
        .collect();
    assert_eq!(
        added,
        [
            "account_settings",
            "account_storage",
            "account_storage_immutable",
            "account_storage_matches_account",
            "account_storage_no_delete",
        ]
    );
}

#[tokio::test]
async fn a_populated_database_keeps_everything_but_the_backend_check() {
    let w = Populated::new().await;
    let before = w.dump().await;
    // The rebuild is only tested if every referencing table has rows.
    for (table, count) in [
        ("accounts", 8),
        ("account_capacity", 8),
        ("backup_accounts", 1),
        ("checkpoint_copies", 1),
    ] {
        assert_eq!(before.count(table), count, "{table}");
    }
    assert!(before.count("shard_objects") > 5);
    assert!(before.count("capacity_reservations") > 0);

    w.open().await.unwrap().close().await;
    w.without_later().await;
    let after = w.dump().await;
    assert_eq!((before.version, after.version), (7, LATEST));
    assert_eq!(after.rows, before.rows, "rows or AUTOINCREMENT marks");
    assert_only_planned_changes(&before.schema, &after.schema);

    let raw = raw_pool(&w.db()).await;
    assert_eq!(common::integrity_check(&raw).await, "ok");
    let broken: i64 = sqlx::query_scalar("SELECT count(*) FROM pragma_foreign_key_check")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(broken, 0);

    // The rebuilt table and the recreated triggers still enforce their rules.
    refused(&raw, "DELETE FROM accounts WHERE id = 8", "hard-deleted").await;
    refused(
        &raw,
        "UPDATE accounts SET localdisk_root = '/elsewhere' WHERE id = 1",
        "immutable",
    )
    .await;
    run(
        &raw,
        "UPDATE accounts SET lifecycle = 'removed' WHERE id = 8",
    )
    .await
    .unwrap();
    refused(
        &raw,
        "UPDATE accounts SET lifecycle = 'active' WHERE id = 8",
        "cannot return",
    )
    .await;
    // Account 6 belongs to host 2; the staged version is on host 1.
    refused(
        &raw,
        "INSERT INTO shard_objects (version_id, host_id, stripe, shard_index, account_id, \
         object_name, object_len, state) \
         SELECT id, 1, 99, 0, 6, 'x', 1, 'planned' FROM file_versions WHERE state = 'staged'",
        "must belong to its host",
    )
    .await;
    refused(
        &raw,
        "INSERT INTO accounts (host_id, label, label_key, backend, created_at_ms) \
         VALUES (99, 'x', 'x', 'example.store', 0)",
        "FOREIGN KEY",
    )
    .await;
    refused(
        &raw,
        "INSERT INTO account_capacity SELECT 99, observed_at_ms, bytes_used, bytes_limit_kind, \
         bytes_limit, objects_used, objects_limit_kind, objects_limit, max_object_kind, \
         max_object_bytes FROM account_capacity WHERE account_id = 1",
        "FOREIGN KEY",
    )
    .await;
    // Ids continue after the mark, not after the highest existing id.
    run(&raw, &plugin_account("next", "example.store"))
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar("SELECT max(id) FROM accounts")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(id, 14);
    raw.close().await;
}

#[tokio::test]
async fn content_written_before_the_migration_is_readable_after_it() {
    let w = Populated::new().await;
    let store = w.open().await.unwrap();
    let keys = Keyring::new(&store).load().await.unwrap();
    let set = BackendSet::open_localdisk(&Registry::new(&store))
        .await
        .unwrap();
    let (content, _) = Pool::open(&store, keys, set, PoolOptions::default())
        .await
        .unwrap();
    let mut out = Vec::new();
    content
        .read_path(&p("/kept.bin"), 0..FILE_LEN, &mut out)
        .await
        .unwrap();
    assert!(out == data(FILE_LEN, 1));
    drop(content);
    store.close().await;
}

#[tokio::test]
async fn the_new_schema_accepts_plugin_accounts_and_refuses_broken_ones() {
    let t = TestPool::new().await;
    let host = Registry::new(&t.store).create_host("h", "f").await.unwrap();
    assert_eq!(host.id, HostId::new(1));
    let raw = raw_pool(&metadata_path(t.dir.path())).await;

    for id in ["Bad.Id", "bad id.x", "single", "a", "", "a_b.c"] {
        refused(&raw, &plugin_account("bad", id), "CHECK").await;
    }
    let long = format!("a.{}", "b".repeat(63));
    refused(&raw, &plugin_account("bad", &long), "CHECK").await;
    refused(
        &raw,
        "INSERT INTO accounts (host_id, label, label_key, backend, localdisk_root, created_at_ms) \
         VALUES (1, 'bad', 'bad', 'example.store', '/root', 0)",
        "CHECK",
    )
    .await;
    refused(&raw, &plugin_account("bad", "localdisk"), "CHECK").await;

    // A new database has no mark to keep: it starts at 0, never at NULL.
    let marks: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'accounts'")
            .fetch_all(&raw)
            .await
            .unwrap();
    assert_eq!(marks, [Some(0)]);
    for (label, backend) in [
        ("a", "example.store"),
        ("b", "example.store"),
        ("c", "example.store"),
        ("d", "other-1.store"),
    ] {
        run(&raw, &plugin_account(label, backend)).await.unwrap();
    }
    run(
        &raw,
        "INSERT INTO accounts (host_id, label, label_key, backend, localdisk_root, created_at_ms) \
         VALUES (1, 'disk', 'disk', 'localdisk', '/root', 0)",
    )
    .await
    .unwrap();

    let storage = |id: i64, plugin: &str, identity: &str, provider: &str| {
        format!(
            "INSERT INTO account_storage (account_id, plugin_id, storage_identity, layout, \
             provider_account) VALUES ({id}, '{plugin}', '{identity}', 1, {provider})"
        )
    };
    let names_plugin = "must name the plugin";
    refused(
        &raw,
        &storage(1, "other-1.store", "s1", "NULL"),
        names_plugin,
    )
    .await;
    refused(
        &raw,
        &storage(99, "example.store", "s1", "NULL"),
        names_plugin,
    )
    .await;
    refused(&raw, &storage(5, "localdisk", "s1", "NULL"), "CHECK").await;
    refused(&raw, &storage(1, "example.store", "", "NULL"), "CHECK").await;
    refused(&raw, &storage(1, "example.store", "s1", "''"), "CHECK").await;

    run(&raw, &storage(1, "example.store", "s1", "NULL"))
        .await
        .unwrap();
    refused(&raw, &storage(2, "example.store", "s1", "NULL"), "UNIQUE").await;
    // Several accounts may be unconfirmed, and another plugin may use the
    // same texts.
    run(&raw, &storage(2, "example.store", "s2", "NULL"))
        .await
        .unwrap();
    run(&raw, &storage(4, "other-1.store", "s1", "'owner-1'"))
        .await
        .unwrap();

    let confirm = |id: i64, value: &str| {
        format!("UPDATE account_storage SET provider_account = {value} WHERE account_id = {id}")
    };
    run(&raw, &confirm(1, "'owner-1'")).await.unwrap();
    refused(&raw, &confirm(2, "'owner-1'"), "UNIQUE").await;
    refused(
        &raw,
        &storage(3, "example.store", "s3", "'owner-1'"),
        "UNIQUE",
    )
    .await;
    for value in ["'owner-2'", "NULL"] {
        refused(&raw, &confirm(1, value), "immutable").await;
    }
    for change in [
        "account_id = 3",
        "plugin_id = 'x.y'",
        "storage_identity = 's9'",
        "layout = 2",
    ] {
        refused(
            &raw,
            &format!("UPDATE account_storage SET {change} WHERE account_id = 1"),
            "immutable",
        )
        .await;
    }
    refused(&raw, "DELETE FROM account_storage", "never deleted").await;

    let settings = |id: i64| format!("INSERT INTO account_settings VALUES ({id}, '{{}}', 0)");
    run(&raw, &settings(1)).await.unwrap();
    run(
        &raw,
        "UPDATE account_settings SET settings = 'x', updated_at_ms = 1 WHERE account_id = 1",
    )
    .await
    .unwrap();
    // Account 5 is a localdisk account; account 3 has no storage row.
    refused(&raw, &settings(5), "FOREIGN KEY").await;
    refused(&raw, &settings(3), "FOREIGN KEY").await;
    raw.close().await;
    t.store.close().await;
}

/// A crash after the script but before SQLx records it: the next start, here
/// of the real binary, runs the script again.
#[tokio::test]
async fn an_applied_but_unrecorded_migration_runs_again() {
    let w = Populated::new().await;
    let before = w.dump().await;
    let raw = raw_pool(&w.db()).await;
    run(&raw, SCRIPT_0008).await.unwrap();
    raw.close().await;
    let applied = w.dump().await;
    assert_eq!(applied.version, 7, "applied, not recorded");
    assert_ne!(applied.schema, before.schema);

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .arg("--state-dir")
        .arg(w.state.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("schema version: {LATEST}")));
    w.without_later().await;
    let after = w.dump().await;
    assert_eq!(after.version, LATEST);
    assert_eq!(after.schema, applied.schema);
    assert_eq!(after.rows, before.rows);
}

/// The script fails at any point before its COMMIT: nothing of it stays, and
/// the real migration still applies.
#[tokio::test]
async fn a_failure_inside_the_script_changes_nothing() {
    let w = Populated::new().await;
    let before = w.dump().await;
    for at in [
        "DROP TABLE accounts;",
        "-- Unchanged from 0002",
        "\nCOMMIT;",
    ] {
        assert_eq!(SCRIPT_0008.matches(at).count(), 1, "{at}");
        let broken = SCRIPT_0008.replace(at, &format!("\nSELECT * FROM no_such_table;\n{at}"));
        let raw = raw_pool(&w.db()).await;
        refused(&raw, &broken, "no_such_table").await;
        raw.close().await;
        assert_eq!(w.dump().await, before, "failed before {at}");
    }
    w.open().await.unwrap().close().await;
    assert_eq!(w.dump().await.version, LATEST);
}

/// Opening fails on a broken reference, leaves the database as it was, and
/// works once the reference is repaired.
#[tokio::test]
async fn an_orphan_reference_stops_the_migration() {
    let w = Populated::new().await;
    let raw = raw_pool(&w.db()).await;
    run(
        &raw,
        "PRAGMA foreign_keys = OFF; INSERT INTO backup_accounts VALUES (999);",
    )
    .await
    .unwrap();
    raw.close().await;
    let before = w.dump().await;

    let error = w.open().await.expect_err("the guard refuses");
    assert!(matches!(error, MetadataError::Migration(_)), "{error}");
    assert!(error.to_string().contains("violations = 0"), "{error}");
    assert_eq!(w.dump().await, before);

    let raw = raw_pool(&w.db()).await;
    run(&raw, "DELETE FROM backup_accounts WHERE account_id = 999")
        .await
        .unwrap();
    raw.close().await;
    w.open().await.unwrap().close().await;
    assert_eq!(w.dump().await.version, LATEST);
}
