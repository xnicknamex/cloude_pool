//! The persistent namespace: directories, files, and minimal file versions.
//!
//! Every mutating operation resolves its paths and applies its changes inside
//! one SQL write transaction on the single writer connection, so concurrent
//! operations are serialized and a failed operation leaves no partial change.
//! No I/O other than SQLite happens inside a transaction.
//!
//! Deleting a node writes a tombstone (`deleted_at_ms`); rows are kept so that
//! node IDs are never reused and old file versions stay attributable.

pub mod locks;
pub mod path;
mod policy;

use std::fmt;
use std::sync::Arc;

use sqlx::{SqliteConnection, SqlitePool};

use crate::clock::{SystemWallClock, WallClock};
use crate::metadata::{
    BEGIN_READ, BEGIN_WRITE, FenceRejected, MetadataStore, TransactionError, in_transaction,
};
pub use locks::{
    Actor, LockDepth, LockHolder, LockInfo, LockOutcome, LockRequest, LockToken, MAX_LIVE_LOCKS,
    MAX_LOCK_OWNER_BYTES, MAX_LOCK_TIMEOUT,
};
use locks::{Scope, drop_locks_in_subtree, require_unlocked};
pub use path::{Name, NamespacePath, PathError};
pub use policy::MirrorChoice;
pub(crate) use policy::{
    Targets, clear_choices_below, effective_targets, inherited_targets, node_id_in,
    policy_generation, require_host, set_choice,
};

/// Largest page [`Namespace::list_dir`] returns.
pub const MAX_LIST_LIMIT: u32 = 1000;

/// Stable identity of a namespace node. Preserved across rename and move;
/// never reused after deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(i64);

impl NodeId {
    /// The root directory.
    pub const ROOT: NodeId = NodeId(1);

    /// The id of a node as a client showed it back, for a [`NodePin`]; a
    /// pin with a wrong id only makes its change fail.
    pub fn new(raw: i64) -> Self {
        Self(raw)
    }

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
    /// For files: the entity tag of the current version. Directories have
    /// none.
    pub etag: Option<ETag>,
}

/// The file a version belongs to; see [`Namespace::version_owner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionOwner {
    /// Its path now, or its last one if it was deleted.
    pub path: NamespacePath,
    pub deleted: bool,
    /// Whether this is the file's current version, not an older retained one.
    pub current: bool,
}

/// Strong entity tag of a committed file version: its id and commit time.
/// The commit time guards against an id issued again after a metadata
/// restore rolled the id sequence back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ETag {
    pub version: FileVersionId,
    pub committed_at_ms: i64,
}

impl ETag {
    /// Parses the quoted form [`fmt::Display`] writes, e.g. `"12.1796000000000"`.
    /// A weak tag (`W/"..."`) or any other form is `None`.
    pub fn parse(value: &str) -> Option<Self> {
        let inner = value.strip_prefix('"')?.strip_suffix('"')?;
        let (version, committed) = inner.split_once('.')?;
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(version) || !digits(committed) {
            return None;
        }
        Some(Self {
            version: FileVersionId(version.parse().ok()?),
            committed_at_ms: committed.parse().ok()?,
        })
    }
}

impl fmt::Display for ETag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}.{}\"", self.version.0, self.committed_at_ms)
    }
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
    /// Fail unless a file exists (HTTP `If-Match: *`).
    MustExist,
    /// Fail unless a file exists whose current version has this entity tag
    /// (HTTP `If-Match`).
    Matches(ETag),
}

/// The node a request's precondition was evaluated against (HTTP
/// `If-Match`, or an ETag condition of `If`). An operation given a pin
/// fails with [`NamespaceError::PreconditionFailed`], changing nothing, if
/// the node at its path is no longer this node with this current version.
/// The check runs in the operation's own transaction, so nothing can change
/// between the check and the operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodePin {
    pub node: NodeId,
    /// For files: the current version observed; `None` for directories.
    pub version: Option<FileVersionId>,
}

impl NodePin {
    /// Pins `node` as observed.
    pub fn of(node: &Node) -> Self {
        Self {
            node: node.id,
            version: node.current_version,
        }
    }

    /// Fails unless the stored node `id` with `current_version_id` is the
    /// pinned one.
    fn check(
        pin: Option<Self>,
        path: &NamespacePath,
        id: i64,
        current_version_id: Option<i64>,
    ) -> Result<(), NamespaceError> {
        let Some(pin) = pin else {
            return Ok(());
        };
        let current = current_version_id.map(FileVersionId);
        if pin.node.0 == id && pin.version == current {
            Ok(())
        } else {
            Err(NamespaceError::PreconditionFailed {
                path: path.clone(),
                current,
            })
        }
    }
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
    /// Atomically replace whatever exists at the destination, file or
    /// directory, as WebDAV `Overwrite: T` does (owner decision
    /// 2026-12-08): the destination and its subtree are tombstoned in the
    /// same transaction, their versions retained. The destination must not
    /// contain the source.
    Replace,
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

/// Totals over a directory's direct children ([`Namespace::dir_summary`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirSummary {
    pub folders: u64,
    pub files: u64,
    /// Files of 0 bytes: namespace entries without content.
    pub empty_files: u64,
    /// Logical bytes of the files' current versions.
    pub bytes: u64,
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
    #[error("cannot move or copy {from} into its own subtree at {to}")]
    MoveIntoSelf {
        from: NamespacePath,
        to: NamespacePath,
    },
    #[error("cannot replace {to}: it contains the source {from}")]
    DestinationContainsSource {
        from: NamespacePath,
        to: NamespacePath,
    },
    /// A change named an existing entry with another case than its stored
    /// name. Reads still find entries case-insensitively.
    #[error("{path}: the existing entry is named {existing:?}; a write must use that spelling")]
    SpellingConflict {
        /// The requested path up to the differently spelled component.
        path: NamespacePath,
        /// That component's stored name.
        existing: String,
    },
    #[error("{path} is locked")]
    Locked {
        /// The root of the lock that refused the change.
        path: NamespacePath,
    },
    #[error("no such live lock covers this path")]
    LockNotFound,
    #[error("the lock belongs to another credential")]
    LockNotHeld,
    #[error("this caller cannot hold locks")]
    NoLockHolder,
    #[error("lock owner description of {0} bytes is too long")]
    LockOwnerTooLong(usize),
    #[error("at most {0} locks may be live at once")]
    TooManyLocks(usize),
    #[error("not permitted: {0}")]
    NotPermitted(&'static str),
    #[error("change refused: {0}")]
    Fenced(#[from] FenceRejected),
    #[error("host {0:?} does not exist")]
    HostNotFound(crate::hosts::HostId),
    /// The mirror policy names no host for a new version at this path.
    #[error("{0}: the mirror policy names no host to store it on")]
    NoMirrorTarget(NamespacePath),
    #[error("the operation would touch more than {limit} nodes")]
    TooManyNodes { limit: usize },
    #[error("random number generator: {0}")]
    Random(String),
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
#[derive(Clone)]
pub struct Namespace {
    writer: SqlitePool,
    reader: SqlitePool,
    /// Timestamps and lock expiry.
    clock: Arc<dyn WallClock>,
}

impl fmt::Debug for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Namespace").finish_non_exhaustive()
    }
}

/// Builds a static `SELECT` over nodes joined with their
/// current version. Queries stay string literals (sqlx rejects dynamic SQL).
macro_rules! select_nodes {
    ($where_clause:literal) => {
        concat!(
            "SELECT n.id, n.parent_id, n.name, n.name_key, n.kind, ",
            "n.current_version_id, v.size_bytes, v.committed_at_ms, n.created_at_ms, ",
            "n.modified_at_ms ",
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
    committed_at_ms: Option<i64>,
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
        let etag = match (self.current_version_id, self.committed_at_ms) {
            (Some(version), Some(committed_at_ms)) => Some(ETag {
                version: FileVersionId(version),
                committed_at_ms,
            }),
            (None, None) => None,
            _ => {
                return Err(NamespaceError::Corrupt(format!(
                    "node {} has a current version that is not committed",
                    self.id
                )));
            }
        };
        Ok(Node {
            id: NodeId(self.id),
            parent_id: self.parent_id.map(NodeId),
            name: self.name,
            kind: NodeKind::from_sql(&self.kind)?,
            current_version: self.current_version_id.map(FileVersionId),
            size_bytes,
            created_at_ms: self.created_at_ms,
            modified_at_ms: self.modified_at_ms,
            etag,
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
        Self::with_clock(store, Arc::new(SystemWallClock))
    }

    /// As [`Namespace::new`], with `clock` for timestamps and lock expiry.
    pub fn with_clock(store: &MetadataStore, clock: Arc<dyn WallClock>) -> Self {
        Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
            clock,
        }
    }

    /// The current time of this namespace's clock.
    pub(crate) fn now(&self) -> Result<i64, NamespaceError> {
        self.clock.unix_ms().ok_or(NamespaceError::Clock)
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

    /// Checks, before a write's expensive part (an upload), that `path`
    /// names its existing components as stored. Advisory: the write's own
    /// transaction checks again, and only that check decides.
    pub async fn check_write_spelling(&self, path: &NamespacePath) -> Result<(), NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let mut current = node_by_id(conn, NodeId::ROOT.0).await?;
                for (index, name) in path.components().iter().enumerate() {
                    if current.kind != NodeKind::Directory.as_sql() {
                        return Ok(());
                    }
                    match lookup_child(conn, current.id, &name.key()).await? {
                        Some(child) => {
                            check_spelling(&child, name, &path.prefix(index + 1))?;
                            current = child;
                        }
                        None => return Ok(()),
                    }
                }
                Ok(())
            },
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
                Ok::<_, NamespaceError>(
                    sqlx::query_as(select_nodes!(
                        "WHERE n.parent_id = ? AND n.deleted_at_ms IS NULL \
                     AND n.name_key > ? ORDER BY n.name_key LIMIT ?"
                    ))
                    .bind(dir.id)
                    .bind(after.map_or("", ListCursor::as_str))
                    .bind(i64::from(limit) + 1)
                    .fetch_all(&mut *conn)
                    .await?,
                )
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

    /// Totals over the direct children of the directory at `path`: one
    /// aggregate over that directory's entries, never its subtree.
    pub async fn dir_summary(&self, path: &NamespacePath) -> Result<DirSummary, NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let dir = resolve_directory(conn, path).await?;
                let (folders, files, empty_files, bytes): (i64, i64, i64, i64) = sqlx::query_as(
                    "SELECT COALESCE(SUM(n.kind = 'directory'), 0), \
                     COALESCE(SUM(n.kind = 'file'), 0), \
                     COALESCE(SUM(n.kind = 'file' AND v.size_bytes = 0), 0), \
                     COALESCE(SUM(v.size_bytes), 0) \
                     FROM nodes n LEFT JOIN file_versions v ON v.id = n.current_version_id \
                     WHERE n.parent_id = ? AND n.deleted_at_ms IS NULL",
                )
                .bind(dir.id)
                .fetch_one(&mut *conn)
                .await?;
                let count = |n: i64| {
                    u64::try_from(n)
                        .map_err(|_| NamespaceError::Corrupt(format!("negative count {n}")))
                };
                Ok(DirSummary {
                    folders: count(folders)?,
                    files: count(files)?,
                    empty_files: count(empty_files)?,
                    bytes: count(bytes)?,
                })
            },
        )
        .await
    }

    /// Creates an empty directory. The parent must exist. Acts as
    /// [`Actor::system`]: locks are honored, none can be satisfied.
    pub async fn create_dir(&self, path: &NamespacePath) -> Result<Node, NamespaceError> {
        self.create_dir_as(path, &Actor::system()).await
    }

    /// [`Namespace::create_dir`] for `actor`: its fence is re-checked and
    /// the locks on the parent must be satisfied, in the same transaction.
    pub async fn create_dir_as(
        &self,
        path: &NamespacePath,
        actor: &Actor<'_>,
    ) -> Result<Node, NamespaceError> {
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let id = create_dir_in(conn, path, actor, now).await?;
                node_by_id(conn, id).await?.into_node()
            },
        )
        .await
    }

    /// Renames and/or moves the node at `from` to `to`, keeping its ID.
    /// The destination parent must be an existing directory. A directory
    /// cannot be moved into itself or its own subtree. A rename that changes
    /// only case or Unicode normalization is allowed. Acts as
    /// [`Actor::system`].
    pub async fn move_node(
        &self,
        from: &NamespacePath,
        to: &NamespacePath,
        mode: MoveMode,
    ) -> Result<Node, NamespaceError> {
        self.move_node_as(from, to, mode, &Actor::system()).await
    }

    /// [`Namespace::move_node`] for `actor`. In one transaction: the fence
    /// is re-checked; the locks on both parents, on the source subtree, and
    /// on a replaced destination subtree must be satisfied; a replaced
    /// destination is tombstoned; locks rooted in the moved or replaced
    /// subtrees are removed (a lock does not move with its node).
    pub async fn move_node_as(
        &self,
        from: &NamespacePath,
        to: &NamespacePath,
        mode: MoveMode,
        actor: &Actor<'_>,
    ) -> Result<Node, NamespaceError> {
        self.move_node_checked(from, to, mode, None, actor).await
    }

    /// [`Namespace::move_node_as`] that also fails, in the same transaction,
    /// unless the source is still the node `pin` names ([`NodePin`]).
    pub async fn move_node_checked(
        &self,
        from: &NamespacePath,
        to: &NamespacePath,
        mode: MoveMode,
        pin: Option<NodePin>,
        actor: &Actor<'_>,
    ) -> Result<Node, NamespaceError> {
        if from.is_root() {
            return Err(NamespaceError::RootImmutable("moved"));
        }
        let Some((to_parent_path, to_name)) = to.split_last() else {
            return Err(NamespaceError::AlreadyExists(NamespacePath::root()));
        };
        let to_key = to_name.key();
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let source = resolve_spelled(conn, from).await?;
                NodePin::check(pin, from, source.id, source.current_version_id)?;
                let dest_parent = resolve_directory_spelled(conn, &to_parent_path).await?;

                if source.kind == NodeKind::Directory.as_sql()
                    && is_ancestor_or_self(conn, source.id, dest_parent.id).await?
                {
                    return Err(NamespaceError::MoveIntoSelf {
                        from: from.clone(),
                        to: to.clone(),
                    });
                }
                let source_parent = source.parent_id.ok_or_else(|| {
                    NamespaceError::Corrupt(format!("non-root node {} has no parent", source.id))
                })?;

                let mut replaced = None;
                if let Some(existing) = lookup_child(conn, dest_parent.id, &to_key).await? {
                    if existing.id == source.id {
                        // Same entry: a no-op, or a case/normalization-only rename.
                        if existing.name == to_name.as_str() {
                            return source.into_node();
                        }
                    } else {
                        check_spelling(&existing, to_name, to)?;
                        check_replaceable(conn, mode, source.id, &source.kind, &existing, from, to)
                            .await?;
                        replaced = Some(existing.id);
                    }
                }

                let mut scopes = vec![
                    Scope::Node(source_parent),
                    Scope::Subtree(source.id),
                    Scope::Node(dest_parent.id),
                ];
                scopes.extend(replaced.map(Scope::Subtree));
                require_unlocked(conn, actor, &scopes, now).await?;

                if let Some(existing) = replaced {
                    drop_locks_in_subtree(conn, existing, now).await?;
                    tombstone_subtree(conn, existing, now).await?;
                }
                drop_locks_in_subtree(conn, source.id, now).await?;
                let had_targets = !policy::effective_targets(conn, source.id).await?.is_empty();
                sqlx::query("UPDATE nodes SET parent_id = ?, name = ?, name_key = ? WHERE id = ?")
                    .bind(dest_parent.id)
                    .bind(to_name.as_str())
                    .bind(&to_key)
                    .bind(source.id)
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| map_unique_violation(e, to))?;
                // A move keeps the node's own mirror choices and inherits the
                // rest from its new parent; one that takes away its last
                // host is refused (ADR 0013).
                if had_targets && policy::effective_targets(conn, source.id).await?.is_empty() {
                    return Err(NamespaceError::NoMirrorTarget(to.clone()));
                }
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
    /// Acts as [`Actor::system`].
    ///
    /// The subtree is collected in a SQLite temp table (not in memory) and
    /// tombstoned deepest level first, so the "no live children" database
    /// trigger still guards every individual tombstone. The single writer is
    /// held for the duration; this is metadata-only work with no other I/O.
    pub async fn delete(&self, path: &NamespacePath) -> Result<DeleteSummary, NamespaceError> {
        self.delete_as(path, &Actor::system()).await
    }

    /// [`Namespace::delete`] for `actor`: the fence is re-checked, the locks
    /// on the parent and in the whole subtree must be satisfied, and the
    /// locks rooted in the subtree are removed, in the same transaction.
    pub async fn delete_as(
        &self,
        path: &NamespacePath,
        actor: &Actor<'_>,
    ) -> Result<DeleteSummary, NamespaceError> {
        self.delete_checked(path, None, actor).await
    }

    /// [`Namespace::delete_as`] that also fails, in the same transaction,
    /// unless the node at `path` is still the one `pin` names
    /// ([`NodePin`]).
    pub async fn delete_checked(
        &self,
        path: &NamespacePath,
        pin: Option<NodePin>,
        actor: &Actor<'_>,
    ) -> Result<DeleteSummary, NamespaceError> {
        if path.is_root() {
            return Err(NamespaceError::RootImmutable("deleted"));
        }
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let node = resolve_spelled(conn, path).await?;
                NodePin::check(pin, path, node.id, node.current_version_id)?;
                let parent = node.parent_id.ok_or_else(|| {
                    NamespaceError::Corrupt(format!("non-root node {} has no parent", node.id))
                })?;
                require_unlocked(
                    conn,
                    actor,
                    &[Scope::Node(parent), Scope::Subtree(node.id)],
                    now,
                )
                .await?;
                drop_locks_in_subtree(conn, node.id, now).await?;
                let summary = tombstone_subtree(conn, node.id, now).await?;
                touch(conn, parent, now).await?;
                Ok(summary)
            },
        )
        .await
    }

    /// The file a committed version belongs to; `None` for a version that
    /// was never committed.
    pub async fn version_owner(
        &self,
        version: FileVersionId,
    ) -> Result<Option<VersionOwner>, NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let row: Option<(i64, bool, bool)> = sqlx::query_as(
                    "SELECT n.id, n.deleted_at_ms IS NOT NULL, n.current_version_id = v.id \
                     FROM file_versions v JOIN nodes n ON n.id = v.node_id WHERE v.id = ?",
                )
                .bind(version.0)
                .fetch_optional(&mut *conn)
                .await?;
                let Some((node, deleted, current)) = row else {
                    return Ok(None);
                };
                Ok(Some(VersionOwner {
                    path: locks::node_path(conn, node).await?,
                    deleted,
                    current,
                }))
            },
        )
        .await
    }

    /// Records a new, invisible file version of `size_bytes` logical bytes.
    pub async fn stage_version(&self, size_bytes: u64) -> Result<FileVersion, NamespaceError> {
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| stage_version_in(conn, size_bytes, now).await,
        )
        .await
    }

    /// Atomically publishes a staged version at `path`: creates the file, or
    /// makes the version current for an existing file. The previously current
    /// version stays committed (retained). On any error nothing changes.
    ///
    /// This commits metadata only and does not check that content exists;
    /// it acts as [`Actor::system`] and has no fenced variant. Client
    /// requests commit through [`Pool::commit_as`](crate::storage::pool::Pool::commit_as),
    /// which requires a complete host (ADR 0007 section 5).
    pub async fn commit_version(
        &self,
        version: FileVersionId,
        path: &NamespacePath,
        precondition: CommitPrecondition,
    ) -> Result<Node, NamespaceError> {
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                commit_version_in(conn, version, path, precondition, &Actor::system(), now).await
            },
        )
        .await
    }

    /// Marks a staged version as abandoned so it can never become visible.
    pub async fn abandon_version(&self, version: FileVersionId) -> Result<(), NamespaceError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| abandon_version_in(conn, version).await,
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

impl TransactionError for NamespaceError {
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self {
        Self::RollbackFailed {
            original: Box::new(original),
            rollback,
        }
    }
}

/// [`Namespace::stage_version`] inside the caller's write transaction.
pub(crate) async fn stage_version_in(
    conn: &mut SqliteConnection,
    size_bytes: u64,
    now: i64,
) -> Result<FileVersion, NamespaceError> {
    let size = i64::try_from(size_bytes).map_err(|_| NamespaceError::SizeTooLarge(size_bytes))?;
    let row: VersionRow = sqlx::query_as(
        "INSERT INTO file_versions (node_id, state, size_bytes, created_at_ms) \
         VALUES (NULL, 'staged', ?, ?) \
         RETURNING id, node_id, state, size_bytes, created_at_ms, committed_at_ms",
    )
    .bind(size)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    row.into_version()
}

/// [`Namespace::commit_version`] inside the caller's write transaction. The
/// locks on the replaced file, or on the parent of a new file, must be
/// satisfied by `actor`; its fence is the caller's to check.
pub(crate) async fn commit_version_in(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    path: &NamespacePath,
    precondition: CommitPrecondition,
    actor: &Actor<'_>,
    now: i64,
) -> Result<Node, NamespaceError> {
    let Some((parent_path, name)) = path.split_last() else {
        return Err(NamespaceError::IsADirectory(NamespacePath::root()));
    };
    let staged = version_by_id(conn, version).await?.into_version()?;
    if staged.state != VersionState::Staged {
        return Err(NamespaceError::VersionNotStaged {
            id: version,
            state: staged.state,
        });
    }
    let parent = resolve_directory_spelled(conn, &parent_path).await?;
    let node_id = match lookup_child(conn, parent.id, &name.key()).await? {
        Some(dir) if dir.kind == NodeKind::Directory.as_sql() => {
            return Err(NamespaceError::IsADirectory(path.clone()));
        }
        Some(file) => {
            check_spelling(&file, name, path)?;
            let current = file.current_version_id.map(FileVersionId);
            let allowed = match precondition {
                CommitPrecondition::Any | CommitPrecondition::MustExist => true,
                CommitPrecondition::MustNotExist => false,
                CommitPrecondition::CurrentVersion(expected) => current == Some(expected),
                CommitPrecondition::Matches(etag) => {
                    current == Some(etag.version)
                        && file.committed_at_ms == Some(etag.committed_at_ms)
                }
            };
            if !allowed {
                return Err(NamespaceError::PreconditionFailed {
                    path: path.clone(),
                    current,
                });
            }
            require_unlocked(conn, actor, &[Scope::Node(file.id)], now).await?;
            mark_committed(conn, version, file.id, now).await?;
            sqlx::query("UPDATE nodes SET current_version_id = ?, modified_at_ms = ? WHERE id = ?")
                .bind(version.0)
                .bind(now)
                .bind(file.id)
                .execute(&mut *conn)
                .await?;
            file.id
        }
        None => {
            if matches!(
                precondition,
                CommitPrecondition::CurrentVersion(_)
                    | CommitPrecondition::MustExist
                    | CommitPrecondition::Matches(_)
            ) {
                return Err(NamespaceError::PreconditionFailed {
                    path: path.clone(),
                    current: None,
                });
            }
            require_unlocked(conn, actor, &[Scope::Node(parent.id)], now).await?;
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
}

/// [`Namespace::abandon_version`] inside the caller's write transaction.
pub(crate) async fn abandon_version_in(
    conn: &mut SqliteConnection,
    version: FileVersionId,
) -> Result<(), NamespaceError> {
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
}

/// The live node at `path`, inside the caller's transaction.
pub(crate) async fn stat_in(
    conn: &mut SqliteConnection,
    path: &NamespacePath,
) -> Result<Node, NamespaceError> {
    resolve(conn, path).await?.into_node()
}

/// Metadata of any version, inside the caller's transaction.
pub(crate) async fn file_version_in(
    conn: &mut SqliteConnection,
    version: FileVersionId,
) -> Result<FileVersion, NamespaceError> {
    version_by_id(conn, version).await?.into_version()
}

/// Creates a directory inside the caller's write transaction after checking
/// the locks on its parent; returns its id.
pub(crate) async fn create_dir_in(
    conn: &mut SqliteConnection,
    path: &NamespacePath,
    actor: &Actor<'_>,
    now: i64,
) -> Result<i64, NamespaceError> {
    let Some((parent_path, name)) = path.split_last() else {
        return Err(NamespaceError::AlreadyExists(NamespacePath::root()));
    };
    let parent = resolve_directory_spelled(conn, &parent_path).await?;
    if lookup_child(conn, parent.id, &name.key()).await?.is_some() {
        return Err(NamespaceError::AlreadyExists(path.clone()));
    }
    require_unlocked(conn, actor, &[Scope::Node(parent.id)], now).await?;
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
    Ok(id)
}

/// One node of a subtree to copy.
#[derive(Debug, Clone)]
pub(crate) struct CopyEntry {
    /// Names below the copied root; empty for the root itself.
    pub relative: Vec<Name>,
    /// The version to copy and its size; `None` for a directory.
    pub file: Option<(FileVersionId, u64)>,
}

/// A consistent snapshot of what a copy reads, parents before children.
#[derive(Debug, Clone)]
pub(crate) struct CopySource {
    pub id: i64,
    pub kind: NodeKind,
    pub entries: Vec<CopyEntry>,
}

/// Snapshots the node at `from` and, if `recursive`, everything below it, in
/// the caller's read transaction. More than `limit` nodes fail.
pub(crate) async fn copy_snapshot_in(
    conn: &mut SqliteConnection,
    from: &NamespacePath,
    pin: Option<NodePin>,
    recursive: bool,
    limit: usize,
) -> Result<CopySource, NamespaceError> {
    fn entry(row: &NodeRow, relative: Vec<Name>) -> Result<CopyEntry, NamespaceError> {
        let file = match (row.current_version_id, row.size_bytes) {
            (Some(version), Some(size)) => Some((
                FileVersionId(version),
                u64::try_from(size)
                    .map_err(|_| NamespaceError::Corrupt(format!("negative size {size}")))?,
            )),
            (None, None) => None,
            _ => {
                return Err(NamespaceError::Corrupt(format!(
                    "node {} half a file",
                    row.id
                )));
            }
        };
        Ok(CopyEntry { relative, file })
    }

    let root = resolve(conn, from).await?;
    NodePin::check(pin, from, root.id, root.current_version_id)?;
    let kind = NodeKind::from_sql(&root.kind)?;
    let mut entries = vec![entry(&root, Vec::new())?];
    if kind == NodeKind::Directory && recursive {
        let mut queue = std::collections::VecDeque::from([(root.id, Vec::<Name>::new())]);
        while let Some((dir, relative)) = queue.pop_front() {
            let room = limit.saturating_sub(entries.len()) + 1;
            let children: Vec<NodeRow> = sqlx::query_as(select_nodes!(
                "WHERE n.parent_id = ? AND n.deleted_at_ms IS NULL ORDER BY n.name_key LIMIT ?"
            ))
            .bind(dir)
            .bind(i64::try_from(room).unwrap_or(i64::MAX))
            .fetch_all(&mut *conn)
            .await?;
            for child in children {
                let name = Name::new(child.name.clone()).map_err(|e| {
                    NamespaceError::Corrupt(format!("stored name of node {}: {e}", child.id))
                })?;
                let mut path = relative.clone();
                path.push(name);
                entries.push(entry(&child, path.clone())?);
                if entries.len() > limit {
                    return Err(NamespaceError::TooManyNodes { limit });
                }
                if child.kind == NodeKind::Directory.as_sql() {
                    queue.push_back((child.id, path));
                }
            }
        }
    }
    if entries.len() > limit {
        return Err(NamespaceError::TooManyNodes { limit });
    }
    Ok(CopySource {
        id: root.id,
        kind,
        entries,
    })
}

/// Checks, in the caller's transaction, that a copy of `source` may be
/// placed at `to` under `mode` and `actor`'s locks. With `apply`, a
/// destination to be replaced is tombstoned (and its locks removed), so the
/// caller can then create the copy. Returns whether a destination existed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_copy_destination_in(
    conn: &mut SqliteConnection,
    source: &CopySource,
    from: &NamespacePath,
    to: &NamespacePath,
    mode: MoveMode,
    actor: &Actor<'_>,
    apply: bool,
    now: i64,
) -> Result<bool, NamespaceError> {
    let Some((parent_path, name)) = to.split_last() else {
        return Err(NamespaceError::AlreadyExists(NamespacePath::root()));
    };
    let dest_parent = resolve_directory_spelled(conn, &parent_path).await?;
    if source.kind == NodeKind::Directory
        && is_ancestor_or_self(conn, source.id, dest_parent.id).await?
    {
        return Err(NamespaceError::MoveIntoSelf {
            from: from.clone(),
            to: to.clone(),
        });
    }
    let mut scopes = vec![Scope::Node(dest_parent.id)];
    let existing = lookup_child(conn, dest_parent.id, &name.key()).await?;
    if let Some(existing) = &existing {
        check_spelling(existing, name, to)?;
        check_replaceable(
            conn,
            mode,
            source.id,
            source.kind.as_sql(),
            existing,
            from,
            to,
        )
        .await?;
        scopes.push(Scope::Subtree(existing.id));
    }
    require_unlocked(conn, actor, &scopes, now).await?;
    if apply && let Some(existing) = &existing {
        drop_locks_in_subtree(conn, existing.id, now).await?;
        tombstone_subtree(conn, existing.id, now).await?;
        touch(conn, dest_parent.id, now).await?;
    }
    Ok(existing.is_some())
}

/// Whether `mode` lets the source (`source_id`, of kind `source_kind`)
/// replace `existing`.
async fn check_replaceable(
    conn: &mut SqliteConnection,
    mode: MoveMode,
    source_id: i64,
    source_kind: &str,
    existing: &NodeRow,
    from: &NamespacePath,
    to: &NamespacePath,
) -> Result<(), NamespaceError> {
    let file = NodeKind::File.as_sql();
    match mode {
        MoveMode::NoReplace => Err(NamespaceError::AlreadyExists(to.clone())),
        MoveMode::ReplaceFile if source_kind != file || existing.kind != file => {
            Err(NamespaceError::AlreadyExists(to.clone()))
        }
        MoveMode::ReplaceFile => Ok(()),
        MoveMode::Replace => {
            if is_ancestor_or_self(conn, existing.id, source_id).await? {
                return Err(NamespaceError::DestinationContainsSource {
                    from: from.clone(),
                    to: to.clone(),
                });
            }
            Ok(())
        }
    }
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

/// [`resolve`] for what a change acts on (a write's target parent, a
/// deleted or moved node): every component must be spelled as stored
/// ([`Name::spelled_as`]).
async fn resolve_spelled(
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
        check_spelling(&current, name, &path.prefix(index + 1))?;
    }
    Ok(current)
}

/// [`resolve_spelled`] for a directory.
async fn resolve_directory_spelled(
    conn: &mut SqliteConnection,
    path: &NamespacePath,
) -> Result<NodeRow, NamespaceError> {
    let current = resolve_spelled(conn, path).await?;
    if current.kind != NodeKind::Directory.as_sql() {
        return Err(NamespaceError::NotADirectory(path.clone()));
    }
    Ok(current)
}

/// Refuses a change naming `existing` (found by `name`'s key) with another
/// case than it is stored with.
fn check_spelling(
    existing: &NodeRow,
    name: &Name,
    path: &NamespacePath,
) -> Result<(), NamespaceError> {
    if name.spelled_as(&existing.name) {
        Ok(())
    } else {
        Err(NamespaceError::SpellingConflict {
            path: path.clone(),
            existing: existing.name.clone(),
        })
    }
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
