//! Persistent WebDAV write locks (M3-2, ADR 0011 section 2), and the
//! [`Actor`] every namespace mutation is checked against.
//!
//! Locks are exclusive write locks stored in SQLite, so they survive a
//! restart. A lock belongs to the credential that created it (one browser
//! session or one device; owner decision 2026-12-08): its token works only
//! together with that credential, and the lock dies when the credential is
//! revoked or expires. The owner's browser session may break any lock.
//!
//! Every mutation (directory creation, move, delete, commit, copy) checks,
//! inside its own write transaction, every live lock that covers what it
//! changes: the parent whose membership changes, the node itself, and for a
//! delete or replacement every lock inside the affected subtree. A change
//! proceeds only if the actor submits each such lock's token and is the
//! lock's holder. Admin and browser writes use the same checks.
//!
//! Locks do not move with their node (RFC 4918 section 9.9.4): moving or
//! deleting a subtree removes the locks rooted in it. A node moved into a
//! locked collection falls under that collection's lock.

use std::fmt;
use std::time::Duration;

use sqlx::SqliteConnection;

use super::{
    BEGIN_READ, BEGIN_WRITE, CommitPrecondition, Name, Namespace, NamespaceError, NamespacePath,
    NodeId, NodeKind, NodeRow, commit_version_in, in_transaction, resolve, stage_version_in,
};
use crate::metadata::WriteFence;

/// Longest lock lifetime granted; a client asking for more (or for
/// `Infinite`) gets this and refreshes the lock.
pub const MAX_LOCK_TIMEOUT: Duration = Duration::from_secs(3600);
/// Largest owner description stored with a lock.
pub const MAX_LOCK_OWNER_BYTES: usize = 4096;
/// Most live locks at once. Lock checks load every live lock, so this bounds
/// their cost.
pub const MAX_LIVE_LOCKS: usize = 1000;

const TOKEN_PREFIX: &str = "urn:uuid:";

/// A lock token: `urn:uuid:` followed by a random UUID.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LockToken(String);

impl LockToken {
    /// Accepts a token in the form this server issues (lowercase hex);
    /// anything else is `None`. A well-formed token need not exist.
    pub fn parse(token: &str) -> Option<Self> {
        let uuid = token.strip_prefix(TOKEN_PREFIX)?;
        let well_formed = uuid.len() == 36
            && uuid.char_indices().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => c == '-',
                _ => matches!(c, '0'..='9' | 'a'..='f'),
            });
        well_formed.then(|| Self(token.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn generate() -> Result<Self, NamespaceError> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| NamespaceError::Random(e.to_string()))?;
        // RFC 9562 version 4, variant 10.
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let mut text = String::with_capacity(45);
        text.push_str(TOKEN_PREFIX);
        for (i, byte) in bytes.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                text.push('-');
            }
            text.push_str(&format!("{byte:02x}"));
        }
        Ok(Self(text))
    }
}

impl fmt::Display for LockToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How far a lock reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockDepth {
    /// The node itself; for a collection, also its membership.
    Zero,
    /// The node and everything below it.
    Infinity,
}

impl LockDepth {
    fn as_sql(self) -> &'static str {
        match self {
            Self::Zero => "0",
            Self::Infinity => "infinity",
        }
    }

    fn from_sql(value: &str) -> Result<Self, NamespaceError> {
        match value {
            "0" => Ok(Self::Zero),
            "infinity" => Ok(Self::Infinity),
            other => Err(NamespaceError::Corrupt(format!("lock depth {other:?}"))),
        }
    }
}

/// The credential a lock belongs to. Raw ids of the auth tables; the auth
/// module converts its principal into this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LockHolder {
    /// An owner browser session.
    Session(i64),
    /// A mount device.
    Device(i64),
}

/// Who performs a namespace change: the fence re-checked inside the write
/// transaction, the credential that may hold locks, and the lock tokens the
/// request submits.
pub struct Actor<'a> {
    fence: Option<&'a dyn WriteFence>,
    holder: Option<LockHolder>,
    tokens: Vec<LockToken>,
}

impl fmt::Debug for Actor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Actor")
            .field("fenced", &self.fence.is_some())
            .field("holder", &self.holder)
            .field("tokens", &self.tokens)
            .finish()
    }
}

impl<'a> Actor<'a> {
    /// The service itself (command line, tests): no credential to re-check,
    /// and no lock can be satisfied, so every lock is honored.
    pub fn system() -> Self {
        Self {
            fence: None,
            holder: None,
            tokens: Vec::new(),
        }
    }

    /// A request checked by `fence` that holds no locks.
    pub fn fenced(fence: &'a dyn WriteFence) -> Self {
        Self {
            fence: Some(fence),
            holder: None,
            tokens: Vec::new(),
        }
    }

    /// A request by `holder`, checked by `fence`, submitting `tokens`. Only
    /// the auth module builds these, from a verified grant.
    pub(crate) fn holding(
        fence: &'a dyn WriteFence,
        holder: LockHolder,
        tokens: Vec<LockToken>,
    ) -> Self {
        Self {
            fence: Some(fence),
            holder: Some(holder),
            tokens,
        }
    }

    pub fn holder(&self) -> Option<LockHolder> {
        self.holder
    }

    pub fn tokens(&self) -> &[LockToken] {
        &self.tokens
    }

    /// Runs the fence, if any, on the transaction's connection.
    pub(crate) async fn check_fence(
        &self,
        conn: &mut SqliteConnection,
    ) -> Result<(), NamespaceError> {
        match self.fence {
            Some(fence) => fence.check(conn).await.map_err(NamespaceError::Fenced),
            None => Ok(()),
        }
    }

    fn satisfies(&self, lock: &LockRow) -> bool {
        self.holder == Some(lock.holder) && self.tokens.iter().any(|t| t.0 == lock.token)
    }
}

/// A request for a new lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockRequest {
    pub depth: LockDepth,
    /// The client's owner description (for WebDAV, the `owner` XML).
    pub owner: Option<String>,
    /// Requested lifetime; `None` means `Infinite`. Clamped to 1 second ..
    /// [`MAX_LOCK_TIMEOUT`].
    pub timeout: Option<Duration>,
}

/// A live lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockInfo {
    pub token: LockToken,
    pub root_id: NodeId,
    pub root: NamespacePath,
    pub depth: LockDepth,
    pub owner: Option<String>,
    pub holder: LockHolder,
    /// The granted lifetime, from creation or the last refresh.
    pub timeout: Duration,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Result of [`Namespace::lock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockOutcome {
    pub lock: LockInfo,
    /// The path did not exist, and an empty file was created to hold the
    /// lock (RFC 4918 section 7.3).
    pub created: bool,
}

/// What a change touches, for the lock check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The node changes (content, or a collection's membership): locks on it
    /// and depth-infinity locks on its ancestors apply.
    Node(i64),
    /// The node and everything below it go away or move: additionally,
    /// every lock rooted inside the subtree applies.
    Subtree(i64),
}

#[derive(Debug, Clone)]
struct LockRow {
    token: String,
    node_id: i64,
    depth: LockDepth,
    owner: Option<String>,
    holder: LockHolder,
    timeout_s: i64,
    created_at_ms: i64,
    expires_at_ms: i64,
}

#[derive(sqlx::FromRow)]
struct RawLockRow {
    token: String,
    node_id: i64,
    depth: String,
    owner: Option<String>,
    session_id: Option<i64>,
    device_id: Option<i64>,
    timeout_s: i64,
    created_at_ms: i64,
    expires_at_ms: i64,
}

impl RawLockRow {
    fn into_row(self) -> Result<LockRow, NamespaceError> {
        let holder = match (self.session_id, self.device_id) {
            (Some(id), None) => LockHolder::Session(id),
            (None, Some(id)) => LockHolder::Device(id),
            _ => {
                return Err(NamespaceError::Corrupt(format!(
                    "lock {} has no single holder",
                    self.token
                )));
            }
        };
        Ok(LockRow {
            depth: LockDepth::from_sql(&self.depth)?,
            token: self.token,
            node_id: self.node_id,
            owner: self.owner,
            holder,
            timeout_s: self.timeout_s,
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
        })
    }
}

/// A lock is live while it has not expired, its root node is live, and its
/// credential is neither revoked nor expired. `?1` is the current time.
macro_rules! live_lock {
    () => {
        "l.expires_at_ms > ?1 \
         AND EXISTS (SELECT 1 FROM nodes ln WHERE ln.id = l.node_id AND ln.deleted_at_ms IS NULL) \
         AND (l.session_id IS NULL OR EXISTS (SELECT 1 FROM sessions s WHERE s.id = l.session_id \
              AND s.revoked_at_ms IS NULL AND s.absolute_expiry_ms > ?1)) \
         AND (l.device_id IS NULL OR EXISTS (SELECT 1 FROM devices d WHERE d.id = l.device_id \
              AND d.revoked_at_ms IS NULL AND (d.expires_at_ms IS NULL OR d.expires_at_ms > ?1)))"
    };
}

macro_rules! lock_columns {
    () => {
        "SELECT l.token, l.node_id, l.depth, l.owner, l.session_id, l.device_id, \
         l.timeout_s, l.created_at_ms, l.expires_at_ms FROM dav_locks l "
    };
}

async fn live_locks(conn: &mut SqliteConnection, now: i64) -> Result<Vec<LockRow>, NamespaceError> {
    let rows: Vec<RawLockRow> = sqlx::query_as(concat!(
        lock_columns!(),
        "WHERE ",
        live_lock!(),
        " ORDER BY l.token"
    ))
    .bind(now)
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter().map(RawLockRow::into_row).collect()
}

async fn live_lock_by_token(
    conn: &mut SqliteConnection,
    token: &LockToken,
    now: i64,
) -> Result<Option<LockRow>, NamespaceError> {
    let row: Option<RawLockRow> = sqlx::query_as(concat!(
        lock_columns!(),
        "WHERE l.token = ?2 AND ",
        live_lock!()
    ))
    .bind(now)
    .bind(token.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(RawLockRow::into_row).transpose()
}

/// Deletes locks that are no longer live.
async fn prune(conn: &mut SqliteConnection, now: i64) -> Result<(), NamespaceError> {
    sqlx::query(concat!(
        "DELETE FROM dav_locks WHERE token IN (SELECT l.token FROM dav_locks l WHERE NOT (",
        live_lock!(),
        "))"
    ))
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `id` followed by its ancestors up to the root.
async fn ancestors(conn: &mut SqliteConnection, id: i64) -> Result<Vec<i64>, NamespaceError> {
    // UNION (not UNION ALL) terminates even on corrupt cyclic data.
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE chain(id) AS ( \
             SELECT ? \
             UNION \
             SELECT n.parent_id FROM nodes n JOIN chain ON n.id = chain.id \
             WHERE n.parent_id IS NOT NULL) \
         SELECT id FROM chain",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?)
}

/// Whether `lock` covers the node `id`, whose ancestor chain (itself first)
/// is `chain`: a lock on the node, or a depth-infinity lock on an ancestor.
fn covers(lock: &LockRow, id: i64, chain: &[i64]) -> bool {
    lock.node_id == id || (lock.depth == LockDepth::Infinity && chain.contains(&lock.node_id))
}

/// Whether `lock` applies to a change of `scope`.
async fn applies(
    conn: &mut SqliteConnection,
    lock: &LockRow,
    scope: Scope,
) -> Result<bool, NamespaceError> {
    Ok(first_applying(conn, std::iter::once(lock), &[scope])
        .await?
        .is_some())
}

/// The first of `locks` that applies to a change of one of `scopes`. Costs
/// one ancestor query per scope, plus one per lock when a subtree is in
/// scope; live locks are bounded by [`MAX_LIVE_LOCKS`].
async fn first_applying<'l>(
    conn: &mut SqliteConnection,
    locks: impl Iterator<Item = &'l LockRow>,
    scopes: &[Scope],
) -> Result<Option<&'l LockRow>, NamespaceError> {
    let mut chains = Vec::with_capacity(scopes.len());
    for &scope in scopes {
        let (Scope::Node(id) | Scope::Subtree(id)) = scope;
        chains.push((scope, id, ancestors(conn, id).await?));
    }
    for lock in locks {
        let mut lock_chain = None;
        for (scope, id, chain) in &chains {
            if covers(lock, *id, chain) {
                return Ok(Some(lock));
            }
            if matches!(scope, Scope::Subtree(_)) {
                if lock_chain.is_none() {
                    lock_chain = Some(ancestors(conn, lock.node_id).await?);
                }
                if lock_chain.as_ref().is_some_and(|c| c.contains(id)) {
                    return Ok(Some(lock));
                }
            }
        }
    }
    Ok(None)
}

/// Fails with [`NamespaceError::Locked`] unless `actor` satisfies every live
/// lock that applies to one of `scopes`. Runs inside the caller's write
/// transaction.
pub(crate) async fn require_unlocked(
    conn: &mut SqliteConnection,
    actor: &Actor<'_>,
    scopes: &[Scope],
    now: i64,
) -> Result<(), NamespaceError> {
    let locks = live_locks(conn, now).await?;
    if locks.iter().all(|lock| actor.satisfies(lock)) {
        return Ok(());
    }
    let unsatisfied = locks.iter().filter(|lock| !actor.satisfies(lock));
    match first_applying(conn, unsatisfied, scopes).await? {
        Some(lock) => Err(NamespaceError::Locked {
            path: node_path(conn, lock.node_id).await?,
        }),
        None => Ok(()),
    }
}

/// Removes every lock rooted at `root` or below it. The caller has already
/// checked that the actor may do so.
pub(crate) async fn drop_locks_in_subtree(
    conn: &mut SqliteConnection,
    root: i64,
    now: i64,
) -> Result<(), NamespaceError> {
    prune(conn, now).await?;
    let rows: Vec<(String, i64)> = sqlx::query_as("SELECT token, node_id FROM dav_locks")
        .fetch_all(&mut *conn)
        .await?;
    for (token, node) in rows {
        if ancestors(conn, node).await?.contains(&root) {
            sqlx::query("DELETE FROM dav_locks WHERE token = ?")
                .bind(token)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// The path of a live node.
pub(crate) async fn node_path(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<NamespacePath, NamespaceError> {
    let names: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE chain(id, parent_id, name, depth) AS ( \
             SELECT id, parent_id, name, 0 FROM nodes WHERE id = ? \
             UNION ALL \
             SELECT n.id, n.parent_id, n.name, c.depth + 1 FROM nodes n \
             JOIN chain c ON n.id = c.parent_id WHERE c.depth < 4096) \
         SELECT name FROM chain WHERE parent_id IS NOT NULL ORDER BY depth DESC",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let mut path = NamespacePath::root();
    for name in names {
        let name = Name::new(name)
            .map_err(|e| NamespaceError::Corrupt(format!("stored name of node {id}: {e}")))?;
        path = path.join(name);
    }
    Ok(path)
}

async fn info(conn: &mut SqliteConnection, row: LockRow) -> Result<LockInfo, NamespaceError> {
    let root = node_path(conn, row.node_id).await?;
    let timeout = u64::try_from(row.timeout_s)
        .map(Duration::from_secs)
        .map_err(|_| NamespaceError::Corrupt(format!("lock timeout {}", row.timeout_s)))?;
    Ok(LockInfo {
        token: LockToken(row.token),
        root_id: NodeId(row.node_id),
        root,
        depth: row.depth,
        owner: row.owner,
        holder: row.holder,
        timeout,
        created_at_ms: row.created_at_ms,
        expires_at_ms: row.expires_at_ms,
    })
}

/// Clamps a requested lifetime to whole seconds in 1 ..= [`MAX_LOCK_TIMEOUT`].
fn granted_timeout(requested: Option<Duration>) -> i64 {
    let max = MAX_LOCK_TIMEOUT.as_secs();
    let secs = requested.map_or(max, |d| d.as_secs().clamp(1, max));
    // At most 3600: always fits.
    i64::try_from(secs).unwrap_or(3600)
}

impl Namespace {
    /// Creates an exclusive write lock on `path` for the actor's credential.
    ///
    /// If nothing exists at `path` but its parent does, an empty file is
    /// created to hold the lock, in the same transaction. Fails with
    /// [`NamespaceError::Locked`] if any live lock already covers the node
    /// (or, for depth infinity, any node below it), whoever holds it.
    pub async fn lock(
        &self,
        path: &NamespacePath,
        request: LockRequest,
        actor: &Actor<'_>,
    ) -> Result<LockOutcome, NamespaceError> {
        let holder = actor.holder.ok_or(NamespaceError::NoLockHolder)?;
        if let Some(owner) = &request.owner
            && owner.len() > MAX_LOCK_OWNER_BYTES
        {
            return Err(NamespaceError::LockOwnerTooLong(owner.len()));
        }
        let timeout_s = granted_timeout(request.timeout);
        let token = LockToken::generate()?;
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                prune(conn, now).await?;
                let live = live_locks(conn, now).await?;
                if live.len() >= MAX_LIVE_LOCKS {
                    return Err(NamespaceError::TooManyLocks(MAX_LIVE_LOCKS));
                }
                let (node, created) = match resolve(conn, path).await {
                    Ok(node) => (node, false),
                    Err(NamespaceError::NotFound(missing)) if missing == *path => {
                        let version = stage_version_in(conn, 0, now).await?;
                        let node = commit_version_in(
                            conn,
                            version.id,
                            path,
                            CommitPrecondition::MustNotExist,
                            actor,
                            now,
                        )
                        .await?;
                        (node_row(conn, node.id.0).await?, true)
                    }
                    Err(e) => return Err(e),
                };
                let scope = match request.depth {
                    LockDepth::Zero => Scope::Node(node.id),
                    LockDepth::Infinity => Scope::Subtree(node.id),
                };
                if let Some(lock) = first_applying(conn, live.iter(), &[scope]).await? {
                    return Err(NamespaceError::Locked {
                        path: node_path(conn, lock.node_id).await?,
                    });
                }
                let (session_id, device_id) = match holder {
                    LockHolder::Session(id) => (Some(id), None),
                    LockHolder::Device(id) => (None, Some(id)),
                };
                let row = LockRow {
                    token: token.0.clone(),
                    node_id: node.id,
                    depth: request.depth,
                    owner: request.owner.clone(),
                    holder,
                    timeout_s,
                    created_at_ms: now,
                    expires_at_ms: now.saturating_add(timeout_s * 1000),
                };
                sqlx::query(
                    "INSERT INTO dav_locks (token, node_id, depth, owner, session_id, device_id, \
                     created_at_ms, timeout_s, expires_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&row.token)
                .bind(row.node_id)
                .bind(row.depth.as_sql())
                .bind(&row.owner)
                .bind(session_id)
                .bind(device_id)
                .bind(row.created_at_ms)
                .bind(row.timeout_s)
                .bind(row.expires_at_ms)
                .execute(&mut *conn)
                .await?;
                Ok(LockOutcome {
                    lock: info(conn, row).await?,
                    created,
                })
            },
        )
        .await
    }

    /// Restarts a lock's timeout. The lock must be live, held by the actor's
    /// credential, and cover `path`.
    pub async fn refresh_lock(
        &self,
        path: &NamespacePath,
        token: &LockToken,
        timeout: Option<Duration>,
        actor: &Actor<'_>,
    ) -> Result<LockInfo, NamespaceError> {
        let timeout_s = granted_timeout(timeout);
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let mut lock = held_lock_covering(conn, path, token, actor, now).await?;
                lock.timeout_s = timeout_s;
                lock.expires_at_ms = now.saturating_add(timeout_s * 1000);
                sqlx::query(
                    "UPDATE dav_locks SET timeout_s = ?, expires_at_ms = ? WHERE token = ?",
                )
                .bind(lock.timeout_s)
                .bind(lock.expires_at_ms)
                .bind(&lock.token)
                .execute(&mut *conn)
                .await?;
                info(conn, lock).await
            },
        )
        .await
    }

    /// Removes a lock. The lock must be live, held by the actor's
    /// credential, and cover `path`.
    pub async fn unlock(
        &self,
        path: &NamespacePath,
        token: &LockToken,
        actor: &Actor<'_>,
    ) -> Result<(), NamespaceError> {
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let lock = held_lock_covering(conn, path, token, actor, now).await?;
                delete_lock(conn, &lock.token).await
            },
        )
        .await
    }

    /// Removes any live lock, whoever holds it. Only an owner browser
    /// session may do this; a device never can.
    pub async fn break_lock(
        &self,
        token: &LockToken,
        actor: &Actor<'_>,
    ) -> Result<LockInfo, NamespaceError> {
        if !matches!(actor.holder, Some(LockHolder::Session(_))) {
            return Err(NamespaceError::NotPermitted(
                "only the owner's browser session can break a lock",
            ));
        }
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let lock = live_lock_by_token(conn, token, now)
                    .await?
                    .ok_or(NamespaceError::LockNotFound)?;
                let token = lock.token.clone();
                let info = info(conn, lock).await?;
                delete_lock(conn, &token).await?;
                Ok(info)
            },
        )
        .await
    }

    /// Live locks that apply to a change of the node at `path` (for lock
    /// discovery): locks on it and depth-infinity locks on its ancestors.
    pub async fn locks_covering(
        &self,
        path: &NamespacePath,
    ) -> Result<Vec<LockInfo>, NamespaceError> {
        let now = self.now()?;
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let node = resolve(conn, path).await?;
                let chain = ancestors(conn, node.id).await?;
                let mut found = Vec::new();
                for lock in live_locks(conn, now).await? {
                    if covers(&lock, node.id, &chain) {
                        found.push(info(conn, lock).await?);
                    }
                }
                Ok(found)
            },
        )
        .await
    }

    /// Every live lock, for the admin view.
    /// [`Namespace::live_locks`] if `wanted`; otherwise none, without a
    /// query.
    pub async fn live_locks_if(&self, wanted: bool) -> Result<Vec<LockInfo>, NamespaceError> {
        if wanted {
            self.live_locks().await
        } else {
            Ok(Vec::new())
        }
    }

    pub async fn live_locks(&self) -> Result<Vec<LockInfo>, NamespaceError> {
        let now = self.now()?;
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let mut found = Vec::new();
                for lock in live_locks(conn, now).await? {
                    found.push(info(conn, lock).await?);
                }
                Ok(found)
            },
        )
        .await
    }

    /// Read-only preflight for a write of the file at `path` (for example
    /// before a PUT uploads its body): fails if a lock the actor does not
    /// satisfy would refuse the commit. The commit checks again.
    pub async fn check_writable(
        &self,
        path: &NamespacePath,
        actor: &Actor<'_>,
    ) -> Result<(), NamespaceError> {
        let Some((parent_path, name)) = path.split_last() else {
            return Err(NamespaceError::IsADirectory(NamespacePath::root()));
        };
        let now = self.now()?;
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let parent = super::resolve_directory(conn, &parent_path).await?;
                let scope = match super::lookup_child(conn, parent.id, &name.key()).await? {
                    Some(node) if node.kind == NodeKind::Directory.as_sql() => {
                        return Err(NamespaceError::IsADirectory(path.clone()));
                    }
                    Some(file) => Scope::Node(file.id),
                    None => Scope::Node(parent.id),
                };
                require_unlocked(conn, actor, &[scope], now).await
            },
        )
        .await
    }
}

async fn node_row(conn: &mut SqliteConnection, id: i64) -> Result<NodeRow, NamespaceError> {
    super::node_by_id(conn, id).await
}

/// The live lock `token`, held by the actor, covering the node at `path`.
async fn held_lock_covering(
    conn: &mut SqliteConnection,
    path: &NamespacePath,
    token: &LockToken,
    actor: &Actor<'_>,
    now: i64,
) -> Result<LockRow, NamespaceError> {
    let lock = live_lock_by_token(conn, token, now)
        .await?
        .ok_or(NamespaceError::LockNotFound)?;
    if actor.holder != Some(lock.holder) {
        return Err(NamespaceError::LockNotHeld);
    }
    let node = resolve(conn, path).await?;
    if !applies(conn, &lock, Scope::Node(node.id)).await? {
        return Err(NamespaceError::LockNotFound);
    }
    Ok(lock)
}

async fn delete_lock(conn: &mut SqliteConnection, token: &str) -> Result<(), NamespaceError> {
    sqlx::query("DELETE FROM dav_locks WHERE token = ?")
        .bind(token)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn generated_tokens_parse_and_differ() {
        let a = LockToken::generate().unwrap();
        let b = LockToken::generate().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.as_str().len(), 45);
        assert_eq!(LockToken::parse(a.as_str()), Some(a.clone()));
        // Version 4, variant 10.
        assert_eq!(&a.as_str()[23..24], "4");
        assert!(matches!(&a.as_str()[28..29], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn foreign_token_forms_are_rejected() {
        for bad in [
            "",
            "urn:uuid:",
            "opaquelocktoken:0f0e0d0c-0b0a-4908-8706-050403020100",
            "urn:uuid:0F0E0D0C-0B0A-4908-8706-050403020100",
            "urn:uuid:0f0e0d0c-0b0a-4908-8706-05040302010",
            "urn:uuid:0f0e0d0c-0b0a-4908-8706-0504030201000",
            "urn:uuid:0f0e0d0c00b0a-4908-8706-050403020100",
            "urn:uuid:0f0e0d0c-0b0a-4908-8706-05040302010g",
        ] {
            assert_eq!(LockToken::parse(bad), None, "{bad:?}");
        }
        assert!(LockToken::parse("urn:uuid:0f0e0d0c-0b0a-4908-8706-050403020100").is_some());
    }

    #[test]
    fn timeouts_are_clamped() {
        assert_eq!(granted_timeout(None), 3600);
        assert_eq!(granted_timeout(Some(Duration::from_secs(7200))), 3600);
        assert_eq!(granted_timeout(Some(Duration::from_secs(600))), 600);
        assert_eq!(granted_timeout(Some(Duration::from_millis(10))), 1);
    }
}
