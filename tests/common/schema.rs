//! Databases as they were before migration 0008, for the upgrade tests.

#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;

use sqlx::{AssertSqlSafe, SqlitePool};

/// The newest migration.
pub const LATEST: i64 = 19;

pub const SCRIPT_0008: &str = include_str!("../../migrations/0008_plugin_accounts.sql");

/// (type, name, SQL) of every schema object with SQL text.
pub type Schema = Vec<(String, String, String)>;

pub async fn run(pool: &SqlitePool, sql: &str) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .map(|_| ())
}

pub async fn schema(pool: &SqlitePool) -> Schema {
    sqlx::query_as("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The schema that migrations 0001-0007 alone produce.
pub async fn schema_0007() -> Schema {
    let dir = tempfile::tempdir().unwrap();
    let migrations = dir.path().join("migrations");
    std::fs::create_dir(&migrations).unwrap();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_str().unwrap() < "0008" {
            std::fs::copy(entry.path(), migrations.join(entry.file_name())).unwrap();
        }
    }
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("db"))
        .create_if_missing(true);
    let pool = SqlitePool::connect_with(options).await.unwrap();
    sqlx::migrate::Migrator::new(migrations)
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let schema = schema(&pool).await;
    pool.close().await;
    schema
}

/// Takes a database that holds only localdisk accounts back to version 7, so
/// tests can fill it through the library first. Checks that the result is
/// what 0001-0007 produce. A later migration must be undone here too:
/// 0009 to 0013 (see [`undo_after_0008`]).
pub async fn downgrade_to_0007(path: &Path) {
    let before = schema_0007().await;
    let mut accounts = String::new();
    let mut others = String::new();
    for (kind, name, sql) in &before {
        if kind == "table" && name == "accounts" {
            accounts = format!("{sql};");
        } else if name.starts_with("accounts_") || name == "shard_objects_insert_rules" {
            others.push_str(&format!("{sql};"));
        }
    }
    let pool = super::raw_pool(path).await;
    undo_after_0008(&pool).await;
    run(
        &pool,
        &format!(
            "PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE; \
             DROP TRIGGER shard_objects_insert_rules; \
             DROP TABLE account_settings; DROP TABLE account_storage; \
             CREATE TEMP TABLE kept AS SELECT * FROM accounts; \
             CREATE TEMP TABLE mark AS SELECT seq FROM sqlite_sequence WHERE name = 'accounts'; \
             DROP TABLE accounts; {accounts} \
             INSERT INTO accounts SELECT * FROM temp.kept; \
             UPDATE sqlite_sequence SET seq = (SELECT seq FROM temp.mark) \
             WHERE name = 'accounts'; {others} \
             DROP TABLE temp.kept; DROP TABLE temp.mark; \
             DELETE FROM _sqlx_migrations WHERE version > 7; \
             COMMIT; PRAGMA foreign_keys = ON;"
        ),
    )
    .await
    .unwrap();
    assert_eq!(schema(&pool).await, before);
    assert_eq!(recorded_version(&pool).await, 7);
    pool.close().await;
}

/// Takes migrations 0009 to 0013 back out of the schema, keeping their
/// records. `shard_objects` gets its 0004 form back; its rows must not use
/// mirror attempts.
pub async fn undo_after_0008(pool: &SqlitePool) {
    let old = schema_0007().await;
    let text = |name: &str| {
        let (_, _, sql) = old.iter().find(|(_, n, _)| n == name).unwrap();
        format!("{sql};")
    };
    let rules = [
        "shard_objects_account",
        "shard_objects_insert_rules",
        "shard_objects_update_rules",
        "shard_objects_no_delete",
        "capacity_reservations_require_staged",
    ]
    .map(text)
    .concat();
    run(
        pool,
        &format!(
            "PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE; \
             DROP TRIGGER audit_owner_created; DROP TRIGGER audit_password_reset; DROP TRIGGER audit_session_started; DROP TRIGGER audit_session_ended; DROP TRIGGER audit_device_created; DROP TRIGGER audit_device_revoked; DROP TRIGGER audit_host_created; DROP TRIGGER audit_account_created; DROP TRIGGER audit_account_lifecycle; DROP TRIGGER audit_localdisk_settings; DROP TRIGGER audit_plugin_settings; DROP TRIGGER audit_restored; \
             DROP TABLE audit_log; DROP TABLE incidents; DROP TABLE orphan_objects; DROP INDEX nodes_deleted; DROP TABLE account_leaving; DROP TABLE upkeep_settings; DROP TABLE account_secrets; DROP TABLE account_health; DROP TABLE mirror_jobs; \
             CREATE TEMP TABLE kept_shards AS SELECT version_id, host_id, stripe, \
             shard_index, account_id, object_name, object_len, state, mac FROM shard_objects; \
             DROP TABLE shard_objects; DROP TRIGGER capacity_reservations_require_staged; \
             {} INSERT INTO shard_objects SELECT * FROM temp.kept_shards; \
             DROP TABLE temp.kept_shards; {rules} \
             DROP TRIGGER mirror_settings_no_delete; DROP TABLE mirror_settings; \
             DROP TABLE mirror_choices; \
             DROP TABLE backup_runs; ALTER TABLE backup_settings DROP COLUMN schedule_minutes; \
             COMMIT; PRAGMA foreign_keys = ON;",
            text("shard_objects")
        ),
    )
    .await
    .unwrap();
}

pub async fn recorded_version(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every row of the named tables, as text.
pub async fn rows(pool: &SqlitePool, tables: &[String]) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for table in tables {
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT 'quote(\"' || name || '\")' FROM pragma_table_info(?)")
                .bind(table)
                .fetch_all(pool)
                .await
                .unwrap();
        let sql = format!(
            "SELECT {} AS r FROM \"{table}\" ORDER BY r",
            columns.join(" || '|' || ")
        );
        let rows = sqlx::query_scalar(AssertSqlSafe(sql))
            .fetch_all(pool)
            .await
            .unwrap();
        out.push((table.clone(), rows));
    }
    out
}
