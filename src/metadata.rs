//! The SQLite metadata store: connection setup, migrations, and snapshots.
//!
//! Concurrency model: exactly one writer connection, so write transactions
//! run one at a time, and a pool of read-only connections sized by [`ReadConnections`]. Readers see
//! committed WAL snapshots and are never blocked by the writer. Write
//! transactions still begin with `BEGIN IMMEDIATE`: it costs nothing with one
//! writer and keeps check-then-write operations correct even if something
//! outside this API (for example the `sqlite3` tool) writes concurrently.
//! Durability uses `synchronous=FULL`; it is not reduced for throughput.
//!
//! Opening requires a [`StateLock`], so only one process uses a state
//! directory's database through this API.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::config::ReadConnections;
use crate::state::StateLock;

/// A check run inside a write transaction just before a change becomes
/// visible, on that transaction's connection: for example, that the
/// credential behind a request is still valid. Because SQLite serializes
/// writers, a revocation committed earlier is always seen, and one committed
/// later is ordered after the change.
pub trait WriteFence: Send + Sync {
    fn check<'c>(
        &'c self,
        conn: &'c mut sqlx::SqliteConnection,
    ) -> Pin<Box<dyn Future<Output = Result<(), FenceRejected>> + Send + 'c>>;
}

/// Why a [`WriteFence`] refused a change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FenceRejected {
    #[error("the credential behind this change is no longer valid")]
    CredentialInvalid,
    #[error("the credential behind this change does not allow writing")]
    ReadOnly,
    #[error("checking the credential failed: {0}")]
    Check(String),
}

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// How long an operation waits for a pooled connection, or for SQLite's
/// write lock (busy handler), before failing.
pub const LOCK_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum MetadataError {
    #[error("metadata database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("metadata migration failed: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("snapshot destination already exists: {}", .0.display())]
    SnapshotDestinationExists(PathBuf),
    #[error("path is not valid UTF-8 and cannot be passed to SQLite: {}", .0.display())]
    NonUtf8Path(PathBuf),
    #[error("cannot make {} private to its owner: {source}", .path.display())]
    Permissions {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Makes the database readable and writable by its owner only: it holds the
/// password hash, credential verifiers, and every file name. A missing
/// database is created, so that SQLite never creates it with the process's
/// default mode; SQLite gives its `-wal` and `-shm` files the database's
/// mode. Files of an earlier version are tightened.
#[cfg(unix)]
fn make_private(database: &Path) -> Result<(), MetadataError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let error = |path: &Path, source| MetadataError::Permissions {
        path: path.to_path_buf(),
        source,
    };
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(database)
        .map_err(|e| error(database, e))?;
    for suffix in ["", "-wal", "-shm"] {
        let mut path = database.as_os_str().to_owned();
        path.push(suffix);
        let path = PathBuf::from(path);
        let mode = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.permissions().mode(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(error(&path, e)),
        };
        if mode & 0o077 != 0 {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| error(&path, e))?;
        }
    }
    Ok(())
}

/// An open, migrated metadata database owned by this process.
#[derive(Debug)]
pub struct MetadataStore {
    writer: SqlitePool,
    reader: SqlitePool,
    read_connections: ReadConnections,
    /// Set once a content [`Pool`](crate::storage::pool::Pool) is opened:
    /// its startup recovery must not run while another pool is writing.
    pool_claimed: AtomicBool,
    /// The same for the [`Backups`](crate::backup::Backups) service.
    backups_claimed: AtomicBool,
    // Declared last: released only after the pools are dropped.
    state: StateLock,
}

impl MetadataStore {
    /// Opens (creating if missing) the database in the locked state
    /// directory and applies all pending migrations before any reader is
    /// opened. On Unix the database is made private to its owner first. The
    /// store keeps the lock until [`MetadataStore::close`].
    pub async fn open(
        state: StateLock,
        read_connections: ReadConnections,
    ) -> Result<Self, MetadataError> {
        #[cfg(unix)]
        make_private(state.metadata_path())?;
        let base = SqliteConnectOptions::new()
            .filename(state.metadata_path())
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(LOCK_WAIT);

        let writer = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(LOCK_WAIT)
            .connect_with(base.clone().create_if_missing(true))
            .await?;
        if let Err(error) = MIGRATOR.run(&writer).await {
            writer.close().await;
            return Err(error.into());
        }

        let reader = match SqlitePoolOptions::new()
            .max_connections(read_connections.get())
            .acquire_timeout(LOCK_WAIT)
            .connect_with(base.read_only(true))
            .await
        {
            Ok(reader) => reader,
            Err(error) => {
                writer.close().await;
                return Err(error.into());
            }
        };

        Ok(Self {
            writer,
            reader,
            read_connections,
            pool_claimed: AtomicBool::new(false),
            backups_claimed: AtomicBool::new(false),
            state,
        })
    }

    pub fn path(&self) -> &Path {
        self.state.metadata_path()
    }

    pub fn state_dir(&self) -> &Path {
        self.state.state_dir()
    }

    pub fn read_connections(&self) -> ReadConnections {
        self.read_connections
    }

    /// The version of the SQLite library actually linked into this binary.
    pub async fn sqlite_version(&self) -> Result<String, MetadataError> {
        let version: String = sqlx::query_scalar("SELECT sqlite_version()")
            .fetch_one(&self.reader)
            .await?;
        Ok(version)
    }

    /// The highest successfully applied migration version.
    pub async fn schema_version(&self) -> Result<i64, MetadataError> {
        let version: Option<i64> =
            sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success = TRUE")
                .fetch_one(&self.reader)
                .await?;
        Ok(version.unwrap_or(0))
    }

    /// Writes a transactionally consistent copy of the database to
    /// `destination` using `VACUUM INTO`. The destination must not exist;
    /// an existing file is never overwritten.
    pub async fn snapshot_to(&self, destination: &Path) -> Result<(), MetadataError> {
        if destination.exists() {
            return Err(MetadataError::SnapshotDestinationExists(
                destination.to_path_buf(),
            ));
        }
        let Some(destination_str) = destination.to_str() else {
            return Err(MetadataError::NonUtf8Path(destination.to_path_buf()));
        };
        sqlx::query("VACUUM INTO ?")
            .bind(destination_str)
            .execute(&self.reader)
            .await?;
        Ok(())
    }

    /// Closes all connections, waiting for in-use connections to be returned.
    /// Committed transactions are already durable; closing is not a commit.
    pub async fn close(self) {
        let Self {
            writer,
            reader,
            state,
            ..
        } = self;
        reader.close().await;
        writer.close().await;
        // Release the state lock only after every connection is closed.
        drop(state);
    }

    pub(crate) fn writer(&self) -> &SqlitePool {
        &self.writer
    }

    pub(crate) fn reader(&self) -> &SqlitePool {
        &self.reader
    }

    /// True the first time only.
    pub(crate) fn claim_pool(&self) -> bool {
        !self.pool_claimed.swap(true, Ordering::SeqCst)
    }

    /// True the first time only.
    pub(crate) fn claim_backups(&self) -> bool {
        !self.backups_claimed.swap(true, Ordering::SeqCst)
    }
}

/// Read transactions see one committed snapshot.
pub(crate) const BEGIN_READ: &str = "BEGIN";

/// Write transactions take SQLite's write lock at their first statement, so a
/// transaction never reads a snapshot that another writer then invalidates.
/// The daemon has one writer connection; this also covers writes from outside
/// this API (for example the `sqlite3` tool) at no cost.
pub(crate) const BEGIN_WRITE: &str = "BEGIN IMMEDIATE";

/// Ids as a JSON array, for `json_each(?)`: one statement for many rows.
pub(crate) fn id_list(ids: impl IntoIterator<Item = i64>) -> String {
    let ids: Vec<String> = ids.into_iter().map(|id| id.to_string()).collect();
    format!("[{}]", ids.join(","))
}

/// Error types of services that run transactions through [`in_transaction`].
pub(crate) trait TransactionError: From<sqlx::Error> {
    /// The operation failed and the explicit rollback also failed. SQLite
    /// still discards the uncommitted transaction when the connection closes.
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self;
}

/// Runs `body` in one transaction and finalizes it explicitly: commit on
/// success, an awaited rollback on error. Neither depends on `Drop`.
///
/// If the future is cancelled mid-transaction, nothing has been committed;
/// sqlx then rolls back before the connection is reused. Cancellation is
/// therefore never a commit, but callers must not treat it as a reported
/// outcome either.
pub(crate) async fn in_transaction<T, E: TransactionError>(
    pool: &SqlitePool,
    begin: &'static str,
    body: impl AsyncFnOnce(&mut sqlx::SqliteConnection) -> Result<T, E>,
) -> Result<T, E> {
    let mut tx = pool.begin_with(begin).await?;
    match body(&mut tx).await {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(original) => match tx.rollback().await {
            Ok(()) => Err(original),
            Err(rollback) => Err(E::rollback_failed(original, rollback)),
        },
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    async fn open_temp() -> (tempfile::TempDir, MetadataStore) {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = crate::config::Config::new(dir.path()).expect("config");
        let lock = StateLock::acquire(&config).expect("state lock");
        let store = MetadataStore::open(lock, ReadConnections::default())
            .await
            .expect("open store");
        (dir, store)
    }

    async fn raw(store: &MetadataStore, sql: &'static str) -> Result<(), sqlx::Error> {
        sqlx::query(sql).execute(store.writer()).await.map(|_| ())
    }

    #[tokio::test]
    async fn database_triggers_backstop_namespace_invariants() {
        let (_dir, store) = open_temp().await;
        raw(&store, "INSERT INTO file_versions (node_id, state, size_bytes, created_at_ms) VALUES (NULL, 'staged', 0, 0)")
            .await
            .unwrap();
        raw(&store, "INSERT INTO nodes (parent_id, name, name_key, kind, current_version_id, created_at_ms, modified_at_ms) VALUES (1, 'f', 'f', 'file', 1, 0, 0)")
            .await
            .unwrap();
        raw(&store, "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) VALUES (1, 'd', 'd', 'directory', 0, 0)")
            .await
            .unwrap();
        raw(&store, "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) VALUES (3, 'child', 'child', 'directory', 0, 0)")
            .await
            .unwrap();

        let rejected = [
            // A child under a file.
            "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) VALUES (2, 'x', 'x', 'directory', 0, 0)",
            // A child under a missing parent.
            "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) VALUES (999, 'x', 'x', 'directory', 0, 0)",
            // A duplicate live sibling key.
            "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) VALUES (1, 'D', 'd', 'directory', 0, 0)",
            // A second root.
            "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) VALUES (NULL, '', '', 'directory', 0, 0)",
            // Changing or deleting the root.
            "UPDATE nodes SET deleted_at_ms = 1 WHERE id = 1",
            "UPDATE nodes SET parent_id = 3 WHERE id = 1",
            // Hard deletes.
            "DELETE FROM nodes WHERE id = 2",
            // Tombstoning a directory with live children.
            "UPDATE nodes SET deleted_at_ms = 1 WHERE id = 3",
            // Changing a node's kind.
            "UPDATE nodes SET kind = 'file' WHERE id = 3",
            // Pointing a file at a version that is not committed for it.
            "UPDATE nodes SET current_version_id = 1 WHERE id = 2",
        ];
        for sql in rejected {
            assert!(raw(&store, sql).await.is_err(), "should be rejected: {sql}");
        }
        store.close().await;
    }

    #[tokio::test]
    async fn reports_linked_sqlite_and_schema_versions() {
        let (_dir, store) = open_temp().await;
        let version = store.sqlite_version().await.unwrap();
        let parts: Vec<u32> = version.split('.').map(|p| p.parse().unwrap()).collect();
        // 3.51.3 carries the WAL-reset fix noted in docs/rust-implementation.md.
        assert!(
            parts.as_slice() >= [3, 51, 3].as_slice(),
            "linked SQLite {version} predates 3.51.3"
        );
        assert_eq!(store.schema_version().await.unwrap(), 19);
        // Migration 0008 switches foreign keys off on the writer connection.
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(store.writer())
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
        store.close().await;
    }
}
