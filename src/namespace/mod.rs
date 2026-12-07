//! The persistent namespace: directories, files, and minimal file versions.
//!
//! Every mutating operation resolves its paths and applies its changes inside
//! one SQL write transaction on the single writer connection, so concurrent
//! operations are serialized and a failed operation leaves no partial change.
//! No I/O other than SQLite happens inside a transaction.
//!
//! Deleting a node writes a tombstone (`deleted_at_ms`); rows are kept so that
//! node IDs are never reused and old file versions stay attributable.

pub mod path;

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::{SqliteConnection, SqlitePool};

use crate::metadata::MetadataStore;
pub use path::{Name, NamespacePath, PathError};

/// Largest page [`Namespace::list_dir`] returns.
pub const MAX_LIST_LIMIT: u32 = 1000;

/// Stable identity of a namespace node. Preserved across rename and move;
/// never reused after deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(i64);

impl NodeId {
    /// The root directory.
    pub const ROOT: NodeId = NodeId(1);

    pub fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "node:{}", self.0)
    }
}

/// Identity of an immutable file version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileVersionId(i64);

impl FileVersionId {
    /// Wraps a raw ID, e.g. one parsed from an external request. The ID is
    /// not validated here; lookups report [`NamespaceError::VersionNotFound`].
    pub fn new(raw: i64) -> Self {
        Self(raw)
    }

    pub fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for FileVersionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "version:{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Directory,
    File,
}

impl NodeKind {
    fn as_sql(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::File => "file",
        }
    }

    fn from_sql(value: &str) -> Result<Self, NamespaceError> {
        match value {
            "directory" => Ok(Self::Directory),
            "file" => Ok(Self::File),
            other => Err(NamespaceError::Corrupt(format!(
                "unknown node kind {other:?}"
            ))),
        }
    }
}

/// A live namespace node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: NodeId,
    /// `None` only for the root.
    pub parent_id: Option<NodeId>,
    /// Name as supplied (empty for the root).
    pub name: String,
    pub kind: NodeKind,
    /// For files: the visible committed version and its logical size.
    pub current_version: Option<FileVersionId>,
    pub size_bytes: Option<u64>,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionState {
    /// Recorded but not visible; may be committed or abandoned.
    Staged,
    /// Published at a node. Older committed versions are retained.
    Committed,
    /// Never published; will not become visible.
    Abandoned,
}

impl VersionState {
    fn from_sql(value: &str) -> Result<Self, NamespaceError> {
        match value {
            "staged" => Ok(Self::Staged),
            "committed" => Ok(Self::Committed),
            "abandoned" => Ok(Self::Abandoned),
            other => Err(NamespaceError::Corrupt(format!(
                "unknown version state {other:?}"
            ))),
        }
    }
}

/// File version metadata. Content storage is not part of M1a.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    pub id: FileVersionId,
    /// Set when committed.
    pub node_id: Option<NodeId>,
    pub state: VersionState,
    pub size_bytes: u64,
    pub created_at_ms: i64,
    pub committed_at_ms: Option<i64>,
}

/// What a commit expects to find at its destination path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitPrecondition {
    /// Create the file or replace whatever version is current.
    Any,
    /// Fail if anything exists at the path.
    MustNotExist,
    /// Fail unless a file exists whose current version is this one.
    CurrentVersion(FileVersionId),
}

/// How [`Namespace::move_node`] treats an existing destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveMode {
    /// Fail if the destination exists.
    NoReplace,
    /// Atomically replace an existing destination file with a source file.
    /// The replaced node is tombstoned; its versions are retained.
    /// Directories are never replaced.
    ReplaceFile,
}

/// Opaque keyset-pagination cursor for [`Namespace::list_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListCursor(String);

impl ListCursor {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn from_string(value: String) -> Self {
        Self(value)
    }
}

/// What a [`Namespace::delete`] call tombstoned, including the target itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeleteSummary {
    pub directories: u64,
    pub files: u64,
}

/// One page of a directory listing, ordered by comparison key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListPage {
    pub entries: Vec<Node>,
    /// Present when more entries may follow.
    pub next: Option<ListCursor>,
}

#[derive(Debug, thiserror::Error)]
pub enum NamespaceError {
    #[error(transparent)]
    InvalidPath(#[from] PathError),
    #[error("not found: {0}")]
    NotFound(NamespacePath),
    #[error("already exists: {0}")]
    AlreadyExists(NamespacePath),
    #[error("not a directory: {0}")]
    NotADirectory(NamespacePath),
    #[error("is a directory: {0}")]
    IsADirectory(NamespacePath),
    #[error("the root directory cannot be {0}")]
    RootImmutable(&'static str),
    #[error("cannot move {from} into its own subtree at {to}")]
    MoveIntoSelf {
        from: NamespacePath,
        to: NamespacePath,
    },
    #[error("{0} not found")]
    VersionNotFound(FileVersionId),
    #[error("{id} is {state:?}, not staged")]
    VersionNotStaged {
        id: FileVersionId,
        state: VersionState,
    },
    #[error("precondition failed at {path}: current version is {current:?}")]
    PreconditionFailed {
        path: NamespacePath,
        current: Option<FileVersionId>,
    },
    #[error("listing limit must be between 1 and {MAX_LIST_LIMIT}, got {0}")]
    InvalidLimit(u32),
    #[error("file size {0} exceeds the supported maximum")]
    SizeTooLarge(u64),
    #[error("system clock is before the Unix epoch or out of range")]
    Clock,
    #[error("metadata database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("metadata is inconsistent: {0}")]
    Corrupt(String),
    /// The operation failed and the explicit rollback also failed. SQLite
    /// still discards the uncommitted transaction when the connection closes.
    #[error("{original} (rollback also failed: {rollback})")]
    RollbackFailed {
        original: Box<NamespaceError>,
        rollback: sqlx::Error,
    },
}

/// Namespace operations over a [`MetadataStore`].
#[derive(Debug, Clone)]
pub struct Namespace {
    writer: SqlitePool,
    reader: SqlitePool,
}

/// Builds a static `SELECT` over nodes joined with their
/// current version. Queries stay string literals (sqlx rejects dynamic SQL).
macro_rules! select_nodes {
    ($where_clause:literal) => {
        concat!(
            "SELECT n.id, n.parent_id, n.name, n.name_key, n.kind, ",
            "n.current_version_id, v.size_bytes, n.created_at_ms, n.modified_at_ms ",
            "FROM nodes n LEFT JOIN file_versions v ON v.id = n.current_version_id ",
            $where_clause
        )
    };
}

#[derive(sqlx::FromRow)]
struct NodeRow {
    id: i64,
    parent_id: Option<i64>,
    name: String,
    name_key: String,
    kind: String,
    current_version_id: Option<i64>,
    size_bytes: Option<i64>,
    created_at_ms: i64,
    modified_at_ms: i64,
}

impl NodeRow {
    fn into_node(self) -> Result<Node, NamespaceError> {
        let size_bytes = self
            .size_bytes
            .map(|size| {
                u64::try_from(size)
                    .map_err(|_| NamespaceError::Corrupt(format!("negative size {size}")))
            })
            .transpose()?;
        Ok(Node {
            id: NodeId(self.id),
            parent_id: self.parent_id.map(NodeId),
            name: self.name,
            kind: NodeKind::from_sql(&self.kind)?,
            current_version: self.current_version_id.map(FileVersionId),
            size_bytes,
            created_at_ms: self.created_at_ms,
            modified_at_ms: self.modified_at_ms,
        })
    }
}

#[derive(sqlx::FromRow)]
struct VersionRow {
    id: i64,
    node_id: Option<i64>,
    state: String,
    size_bytes: i64,
    created_at_ms: i64,
    committed_at_ms: Option<i64>,
}

impl VersionRow {
    fn into_version(self) -> Result<FileVersion, NamespaceError> {
        let size_bytes = u64::try_from(self.size_bytes)
            .map_err(|_| NamespaceError::Corrupt(format!("negative size {}", self.size_bytes)))?;
        Ok(FileVersion {
            id: FileVersionId(self.id),
            node_id: self.node_id.map(NodeId),
            state: VersionState::from_sql(&self.state)?,
            size_bytes,
            created_at_ms: self.created_at_ms,
            committed_at_ms: self.committed_at_ms,
        })
    }
}

impl Namespace {
    pub fn new(store: &MetadataStore) -> Self {
        Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
        }
    }

    /// Returns the live node at `path`.
    pub async fn stat(&self, path: &NamespacePath) -> Result<Node, NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| resolve(conn, path).await?.into_node(),
        )
        .await
    }

    /// Lists up to `limit` live children of the directory at `path`, starting
    /// after `after`, ordered by comparison key. Both reads happen in one
    /// read transaction, so a page reflects a single committed state.
    pub async fn list_dir(
        &self,
        path: &NamespacePath,
        after: Option<&ListCursor>,
        limit: u32,
    ) -> Result<ListPage, NamespaceError> {
        if limit == 0 || limit > MAX_LIST_LIMIT {
            return Err(NamespaceError::InvalidLimit(limit));
        }
        let rows: Vec<NodeRow> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let dir = resolve_directory(conn, path).await?;
                Ok(sqlx::query_as(select_nodes!(
                    "WHERE n.parent_id = ? AND n.deleted_at_ms IS NULL \
                     AND n.name_key > ? ORDER BY n.name_key LIMIT ?"
                ))
                .bind(dir.id)
                .bind(after.map_or("", ListCursor::as_str))
                .bind(i64::from(limit) + 1)
                .fetch_all(&mut *conn)
                .await?)
            },
        )
        .await?;

        let limit = limit as usize;
        let has_more = rows.len() > limit;
        let mut entries = Vec::with_capacity(rows.len().min(limit));
        let mut last_key = None;
        for row in rows.into_iter().take(limit) {
            last_key = Some(row.name_key.clone());
            entries.push(row.into_node()?);
        }
        let next = if has_more {
            last_key.map(ListCursor)
        } else {
            None
        };
        Ok(ListPage { entries, next })
    }

    /// Creates an empty directory. The parent must exist.
    pub async fn create_dir(&self, path: &NamespacePath) -> Result<Node, NamespaceError> {
        let Some((parent_path, name)) = path.split_last() else {
            return Err(NamespaceError::AlreadyExists(NamespacePath::root()));
        };
        let now = now_ms()?;
        in_transaction(&self.writer, BEGIN_WRITE, async |conn: &mut SqliteConnection| {
            let parent = resolve_directory(conn, &parent_path).await?;
            if lookup_child(conn, parent.id, &name.key()).await?.is_some() {
                return Err(NamespaceError::AlreadyExists(path.clone()));
            }
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) \
                 VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
            )
            .bind(parent.id)
            .bind(name.as_str())
            .bind(name.key())
            .bind(NodeKind::Directory.as_sql())
            .bind(now)
            .bind(now)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| map_unique_violation(e, path))?;
            touch(conn, parent.id, now).await?;
            node_by_id(conn, id).await?.into_node()
        })
        .await
    }

    /// Renames and/or moves the node at `from` to `to`, keeping its ID.
    /// The destination parent must be an existing directory. A directory
    /// cannot be moved into itself or its own subtree. A rename that changes
    /// only case or Unicode normalization is allowed.
    pub async fn move_node(
        &self,
        from: &NamespacePath,
        to: &NamespacePath,
        mode: MoveMode,
    ) -> Result<Node, NamespaceError> {
        if from.is_root() {
            return Err(NamespaceError::RootImmutable("moved"));
        }
        let Some((to_parent_path, to_name)) = to.split_last() else {
            return Err(NamespaceError::AlreadyExists(NamespacePath::root()));
        };
        let to_key = to_name.key();
        let now = now_ms()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let source = resolve(conn, from).await?;
                let dest_parent = resolve_directory(conn, &to_parent_path).await?;

                if source.kind == NodeKind::Directory.as_sql()
                    && is_ancestor_or_self(conn, source.id, dest_parent.id).await?
                {
                    return Err(NamespaceError::MoveIntoSelf {
                        from: from.clone(),
                        to: to.clone(),
                    });
                }

                if let Some(existing) = lookup_child(conn, dest_parent.id, &to_key).await? {
                    if existing.id == source.id {
                        // Same entry: a no-op, or a case/normalization-only rename.
                        if existing.name == to_name.as_str() {
                            return source.into_node();
                        }
                    } else {
                        let replaceable = mode == MoveMode::ReplaceFile
                            && source.kind == NodeKind::File.as_sql()
                            && existing.kind == NodeKind::File.as_sql();
                        if !replaceable {
                            return Err(NamespaceError::AlreadyExists(to.clone()));
                        }
                        tombstone(conn, existing.id, now).await?;
                    }
                }

                let source_parent = source.parent_id.ok_or_else(|| {
                    NamespaceError::Corrupt(format!("non-root node {} has no parent", source.id))
                })?;
                sqlx::query("UPDATE nodes SET parent_id = ?, name = ?, name_key = ? WHERE id = ?")
                    .bind(dest_parent.id)
                    .bind(to_name.as_str())
                    .bind(&to_key)
                    .bind(source.id)
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| map_unique_violation(e, to))?;
                touch(conn, source_parent, now).await?;
                if dest_parent.id != source_parent {
                    touch(conn, dest_parent.id, now).await?;
                }
                node_by_id(conn, source.id).await?.into_node()
            },
        )
        .await
    }

    /// Deletes a file, or a directory together with everything below it, by
    /// writing tombstones. The whole subtree is deleted in one transaction:
    /// either every node is tombstoned or none is. Names become reusable;
    /// node IDs are never reused; versions of deleted files are retained.
    ///
    /// The subtree is collected in a SQLite temp table (not in memory) and
    /// tombstoned deepest level first, so the "no live children" database
    /// trigger still guards every individual tombstone. The single writer is
    /// held for the duration; this is metadata-only work with no other I/O.
    pub async fn delete(&self, path: &NamespacePath) -> Result<DeleteSummary, NamespaceError> {
        if path.is_root() {
            return Err(NamespaceError::RootImmutable("deleted"));
        }
        let now = now_ms()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let node = resolve(conn, path).await?;
                let parent = node.parent_id.ok_or_else(|| {
                    NamespaceError::Corrupt(format!("non-root node {} has no parent", node.id))
                })?;
                let summary = tombstone_subtree(conn, node.id, now).await?;
                touch(conn, parent, now).await?;
                Ok(summary)
            },
        )
        .await
    }

    /// Records a new, invisible file version of `size_bytes` logical bytes.
    pub async fn stage_version(&self, size_bytes: u64) -> Result<FileVersion, NamespaceError> {
        let size =
            i64::try_from(size_bytes).map_err(|_| NamespaceError::SizeTooLarge(size_bytes))?;
        let now = now_ms()?;
        let row: VersionRow = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                Ok(sqlx::query_as(
                    "INSERT INTO file_versions (node_id, state, size_bytes, created_at_ms) \
                 VALUES (NULL, 'staged', ?, ?) \
                 RETURNING id, node_id, state, size_bytes, created_at_ms, committed_at_ms",
                )
                .bind(size)
                .bind(now)
                .fetch_one(&mut *conn)
                .await?)
            },
        )
        .await?;
        row.into_version()
    }

    /// Atomically publishes a staged version at `path`: creates the file, or
    /// makes the version current for an existing file. The previously current
    /// version stays committed (retained). On any error nothing changes.
    pub async fn commit_version(
        &self,
        version: FileVersionId,
        path: &NamespacePath,
        precondition: CommitPrecondition,
    ) -> Result<Node, NamespaceError> {
        let Some((parent_path, name)) = path.split_last() else {
            return Err(NamespaceError::IsADirectory(NamespacePath::root()));
        };
        let now = now_ms()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let staged = version_by_id(conn, version).await?.into_version()?;
                if staged.state != VersionState::Staged {
                    return Err(NamespaceError::VersionNotStaged {
                        id: version,
                        state: staged.state,
                    });
                }
                let parent = resolve_directory(conn, &parent_path).await?;
                let node_id = match lookup_child(conn, parent.id, &name.key()).await? {
                    Some(dir) if dir.kind == NodeKind::Directory.as_sql() => {
                        return Err(NamespaceError::IsADirectory(path.clone()));
                    }
                    Some(file) => {
                        let current = file.current_version_id.map(FileVersionId);
                        let allowed = match precondition {
                            CommitPrecondition::Any => true,
                            CommitPrecondition::MustNotExist => false,
                            CommitPrecondition::CurrentVersion(expected) => {
                                current == Some(expected)
                            }
                        };
                        if !allowed {
                            return Err(NamespaceError::PreconditionFailed {
                                path: path.clone(),
                                current,
                            });
                        }
                        mark_committed(conn, version, file.id, now).await?;
                        sqlx::query(
                        "UPDATE nodes SET current_version_id = ?, modified_at_ms = ? WHERE id = ?",
                    )
                    .bind(version.0)
                    .bind(now)
                    .bind(file.id)
                    .execute(&mut *conn)
                    .await?;
                        file.id
                    }
                    None => {
                        if let CommitPrecondition::CurrentVersion(_) = precondition {
                            return Err(NamespaceError::PreconditionFailed {
                                path: path.clone(),
                                current: None,
                            });
                        }
                        let id: i64 = sqlx::query_scalar(
                        "INSERT INTO nodes (parent_id, name, name_key, kind, current_version_id, \
                         created_at_ms, modified_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
                    )
                    .bind(parent.id)
                    .bind(name.as_str())
                    .bind(name.key())
                    .bind(NodeKind::File.as_sql())
                    .bind(version.0)
                    .bind(now)
                    .bind(now)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(|e| map_unique_violation(e, path))?;
                        mark_committed(conn, version, id, now).await?;
                        touch(conn, parent.id, now).await?;
                        id
                    }
                };
                node_by_id(conn, node_id).await?.into_node()
            },
        )
        .await
    }

    /// Marks a staged version as abandoned so it can never become visible.
    pub async fn abandon_version(&self, version: FileVersionId) -> Result<(), NamespaceError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let row = version_by_id(conn, version).await?.into_version()?;
                if row.state != VersionState::Staged {
                    return Err(NamespaceError::VersionNotStaged {
                        id: version,
                        state: row.state,
                    });
                }
                sqlx::query("UPDATE file_versions SET state = 'abandoned' WHERE id = ?")
                    .bind(version.0)
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            },
        )
        .await
    }

    /// Returns metadata for any version, including retained and abandoned ones.
    pub async fn file_version(
        &self,
        version: FileVersionId,
    ) -> Result<FileVersion, NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| version_by_id(conn, version).await?.into_version(),
        )
        .await
    }
}

/// Runs `body` in one transaction and finalizes it explicitly: commit on
/// success, an awaited rollback on error. Neither depends on `Drop`.
///
/// If the future is cancelled mid-transaction, nothing has been committed;
/// sqlx then rolls back before the connection is reused. Cancellation is
/// therefore never a commit, but callers must not treat it as a reported
/// outcome either.
/// Read transactions see one committed snapshot.
const BEGIN_READ: &str = "BEGIN";

/// Write transactions take SQLite's write lock at their first statement, so a
/// transaction never reads a snapshot that another writer then invalidates.
/// The daemon has one writer connection; this also covers writes from outside
/// this API (for example the `sqlite3` tool) at no cost.
const BEGIN_WRITE: &str = "BEGIN IMMEDIATE";

async fn in_transaction<T>(
    pool: &SqlitePool,
    begin: &'static str,
    body: impl AsyncFnOnce(&mut SqliteConnection) -> Result<T, NamespaceError>,
) -> Result<T, NamespaceError> {
    let mut tx = pool.begin_with(begin).await?;
    match body(&mut tx).await {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(original) => match tx.rollback().await {
            Ok(()) => Err(original),
            Err(rollback) => Err(NamespaceError::RollbackFailed {
                original: Box::new(original),
                rollback,
            }),
        },
    }
}

fn now_ms() -> Result<i64, NamespaceError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| NamespaceError::Clock)?;
    i64::try_from(elapsed.as_millis()).map_err(|_| NamespaceError::Clock)
}

fn map_unique_violation(error: sqlx::Error, path: &NamespacePath) -> NamespaceError {
    match &error {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            NamespaceError::AlreadyExists(path.clone())
        }
        _ => NamespaceError::Database(error),
    }
}

async fn node_by_id(conn: &mut SqliteConnection, id: i64) -> Result<NodeRow, NamespaceError> {
    sqlx::query_as(select_nodes!("WHERE n.id = ? AND n.deleted_at_ms IS NULL"))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| NamespaceError::Corrupt(format!("node {id} vanished inside a transaction")))
}

async fn lookup_child(
    conn: &mut SqliteConnection,
    parent_id: i64,
    name_key: &str,
) -> Result<Option<NodeRow>, NamespaceError> {
    Ok(sqlx::query_as(select_nodes!(
        "WHERE n.parent_id = ? AND n.name_key = ? AND n.deleted_at_ms IS NULL"
    ))
    .bind(parent_id)
    .bind(name_key)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Walks `path` from the root, one indexed lookup per component.
async fn resolve(
    conn: &mut SqliteConnection,
    path: &NamespacePath,
) -> Result<NodeRow, NamespaceError> {
    let mut current = node_by_id(conn, NodeId::ROOT.0).await?;
    for (index, name) in path.components().iter().enumerate() {
        if current.kind != NodeKind::Directory.as_sql() {
            return Err(NamespaceError::NotADirectory(path.prefix(index)));
        }
        current = lookup_child(conn, current.id, &name.key())
            .await?
            .ok_or_else(|| NamespaceError::NotFound(path.prefix(index + 1)))?;
    }
    Ok(current)
}

async fn resolve_directory(
    conn: &mut SqliteConnection,
    path: &NamespacePath,
) -> Result<NodeRow, NamespaceError> {
    let node = resolve(conn, path).await?;
    if node.kind != NodeKind::Directory.as_sql() {
        return Err(NamespaceError::NotADirectory(path.clone()));
    }
    Ok(node)
}

/// True when `ancestor` is `node` or one of its ancestors. `UNION` (not
/// `UNION ALL`) guarantees termination even on corrupt cyclic data.
async fn is_ancestor_or_self(
    conn: &mut SqliteConnection,
    ancestor: i64,
    node: i64,
) -> Result<bool, NamespaceError> {
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE chain(id) AS ( \
             SELECT ? \
             UNION \
             SELECT n.parent_id FROM nodes n JOIN chain ON n.id = chain.id \
             WHERE n.parent_id IS NOT NULL) \
         SELECT EXISTS (SELECT 1 FROM chain WHERE id = ?)",
    )
    .bind(node)
    .bind(ancestor)
    .fetch_one(&mut *conn)
    .await?)
}

async fn touch(conn: &mut SqliteConnection, id: i64, now: i64) -> Result<(), NamespaceError> {
    sqlx::query("UPDATE nodes SET modified_at_ms = ? WHERE id = ?")
        .bind(now)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Tombstones `root_id` and all of its live descendants, children before
/// parents. Downward traversal from a node reachable from the namespace root
/// cannot loop: every descendant's parent chain leads back through `root_id`.
async fn tombstone_subtree(
    conn: &mut SqliteConnection,
    root_id: i64,
    now: i64,
) -> Result<DeleteSummary, NamespaceError> {
    sqlx::query(
        "CREATE TEMP TABLE IF NOT EXISTS delete_scope \
         (id INTEGER PRIMARY KEY, depth INTEGER NOT NULL)",
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS temp.delete_scope_by_depth ON delete_scope (depth)")
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM temp.delete_scope")
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "WITH RECURSIVE subtree(id, depth) AS ( \
             SELECT ?, 0 \
             UNION ALL \
             SELECT n.id, s.depth + 1 FROM nodes n JOIN subtree s ON n.parent_id = s.id \
             WHERE n.deleted_at_ms IS NULL) \
         INSERT INTO temp.delete_scope (id, depth) SELECT id, depth FROM subtree",
    )
    .bind(root_id)
    .execute(&mut *conn)
    .await?;

    let (directories, files, max_depth): (i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(n.kind = 'directory'), 0), COALESCE(SUM(n.kind = 'file'), 0), \
         COALESCE(MAX(d.depth), 0) \
         FROM temp.delete_scope d JOIN nodes n ON n.id = d.id",
    )
    .fetch_one(&mut *conn)
    .await?;

    for depth in (0..=max_depth).rev() {
        sqlx::query(
            "UPDATE nodes SET deleted_at_ms = ? \
             WHERE id IN (SELECT id FROM temp.delete_scope WHERE depth = ?)",
        )
        .bind(now)
        .bind(depth)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query("DELETE FROM temp.delete_scope")
        .execute(&mut *conn)
        .await?;

    let count = |value: i64| {
        u64::try_from(value)
            .map_err(|_| NamespaceError::Corrupt(format!("negative delete count {value}")))
    };
    Ok(DeleteSummary {
        directories: count(directories)?,
        files: count(files)?,
    })
}

async fn tombstone(conn: &mut SqliteConnection, id: i64, now: i64) -> Result<(), NamespaceError> {
    sqlx::query("UPDATE nodes SET deleted_at_ms = ? WHERE id = ?")
        .bind(now)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn version_by_id(
    conn: &mut SqliteConnection,
    version: FileVersionId,
) -> Result<VersionRow, NamespaceError> {
    sqlx::query_as(
        "SELECT id, node_id, state, size_bytes, created_at_ms, committed_at_ms \
         FROM file_versions WHERE id = ?",
    )
    .bind(version.0)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(NamespaceError::VersionNotFound(version))
}

async fn mark_committed(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    node_id: i64,
    now: i64,
) -> Result<(), NamespaceError> {
    sqlx::query(
        "UPDATE file_versions SET state = 'committed', node_id = ?, committed_at_ms = ? \
         WHERE id = ? AND state = 'staged'",
    )
    .bind(node_id)
    .bind(now)
    .bind(version.0)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn p(path: &str) -> NamespacePath {
        NamespacePath::parse(path).expect("valid path")
    }

    /// Live nodes whose parent is tombstoned or missing.
    async fn orphan_count(ns: &Namespace) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM nodes c LEFT JOIN nodes p ON p.id = c.parent_id \
             WHERE c.deleted_at_ms IS NULL AND c.parent_id IS NOT NULL \
             AND (p.id IS NULL OR p.deleted_at_ms IS NOT NULL)",
        )
        .fetch_one(&ns.reader)
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn recursive_delete_racing_creates_leaves_no_orphans() {
        race_delete_against_creates(4).await;
        race_delete_against_creates(1).await;
    }

    async fn race_delete_against_creates(readers: u32) {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::config::Config::new(dir.path()).unwrap();
        let lock = crate::state::StateLock::acquire(&config).unwrap();
        let readers = crate::config::ReadConnections::new(readers).unwrap();
        let store = MetadataStore::open(lock, readers).await.unwrap();
        let ns = Namespace::new(&store);
        for round in 0..5 {
            ns.create_dir(&p("/victim")).await.unwrap();
            ns.create_dir(&p("/victim/sub")).await.unwrap();
            let mut creators = Vec::new();
            for i in 0..12 {
                let ns = ns.clone();
                creators.push(tokio::spawn(async move {
                    ns.create_dir(&p(&format!("/victim/sub/c{i}"))).await
                }));
            }
            let deleter = {
                let ns = ns.clone();
                tokio::spawn(async move { ns.delete(&p("/victim")).await })
            };
            deleter.await.unwrap().unwrap();
            for creator in creators {
                match creator.await.unwrap() {
                    // Created before the delete (then deleted) or after it (parent gone).
                    Ok(_) | Err(NamespaceError::NotFound(_)) => {}
                    Err(other) => panic!("readers {readers:?} round {round}: unexpected {other:?}"),
                }
            }
            assert!(matches!(
                ns.stat(&p("/victim")).await,
                Err(NamespaceError::NotFound(_))
            ));
            assert_eq!(
                orphan_count(&ns).await,
                0,
                "readers {readers:?} round {round}"
            );
        }
        store.close().await;
    }
}
