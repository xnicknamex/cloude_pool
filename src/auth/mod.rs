//! Owner login, browser sessions, and per-device mount credentials (M2-1).
//!
//! Three credential families stay separate: the owner password (Argon2id,
//! browser login only), opaque session tokens (browser), and device app
//! passwords (mounts, never administration). Provider credentials and data
//! keys are elsewhere. Validity lives in transactional metadata; a
//! [`Grant`] is re-checked inside the transaction that commits a write.

mod password;
mod secrets;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::OnceCell;
use unicode_normalization::UnicodeNormalization;

use crate::clock::WallClock;
use crate::metadata::{
    BEGIN_READ, BEGIN_WRITE, FenceRejected, MetadataStore, TransactionError, WriteFence,
    in_transaction,
};
use crate::namespace::{Actor, LockHolder, LockToken};

pub use password::{M_COST_KIB, P_COST, T_COST};
pub use secrets::{AppPassword, MAX_PASSWORD_CHARS, MIN_PASSWORD_CHARS, Password, SessionToken};

use password::Hasher;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// Session lifetimes and resource bounds. The defaults are the owner's
/// choice: seven days idle, thirty days at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthPolicy {
    /// A session unused this long ends.
    pub session_idle: Duration,
    /// A session ends this long after login, however much it is used.
    pub session_absolute: Duration,
    /// Last-use times are written at most this often per credential.
    pub touch_interval: Duration,
    /// Active sessions beyond this end, least recently used first.
    pub max_sessions: u32,
    /// Active device credentials allowed at once.
    pub max_devices: u32,
    /// Password hashes computed at once; more are refused as busy.
    pub concurrent_hashes: usize,
}

impl Default for AuthPolicy {
    fn default() -> Self {
        Self {
            session_idle: Duration::from_millis(7 * DAY_MS),
            session_absolute: Duration::from_millis(30 * DAY_MS),
            touch_interval: Duration::from_secs(60),
            max_sessions: 32,
            max_devices: 256,
            concurrent_hashes: 2,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("no owner account exists yet")]
    NotInitialized,
    #[error("the owner account already exists")]
    AlreadyInitialized,
    /// Deliberately uninformative: wrong user, password, token, revoked,
    /// expired, or unknown credentials all look the same.
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("too many password checks at once; try again")]
    Busy,
    #[error("invalid username: {0}")]
    InvalidUsername(&'static str),
    #[error("invalid password: {0}")]
    InvalidPassword(&'static str),
    #[error("invalid device label: {0}")]
    InvalidLabel(&'static str),
    #[error("device expiry must be in the future")]
    InvalidExpiry,
    #[error("invalid auth policy: {0}")]
    InvalidPolicy(&'static str),
    #[error("at most {0} device credentials can be active")]
    TooManyDevices(u32),
    #[error("device credential {0:?} does not exist")]
    DeviceNotFound(DeviceId),
    #[error("session {0:?} does not exist")]
    SessionNotFound(SessionId),
    #[error("password hashing: {0}")]
    Hash(String),
    #[error("random number generator: {0}")]
    Random(String),
    #[error("blocking worker failed: {0}")]
    Worker(String),
    #[error("system clock is unavailable")]
    Clock,
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("metadata corrupt: {0}")]
    Corrupt(String),
    #[error("{original}; rollback also failed: {rollback}")]
    RollbackFailed {
        original: Box<AuthError>,
        rollback: sqlx::Error,
    },
}

impl TransactionError for AuthError {
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self {
        Self::RollbackFailed {
            original: Box::new(original),
            rollback,
        }
    }
}

macro_rules! id_type {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(i64);

        impl $name {
            pub const fn new(raw: i64) -> Self {
                Self(raw)
            }

            pub const fn get(self) -> i64 {
                self.0
            }
        }
    };
}

id_type!(SessionId);
id_type!(DeviceId);

/// What a device credential may do. Neither allows administration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    ReadOnly,
    ReadWrite,
}

impl Capability {
    fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::ReadWrite => "read-write",
        }
    }

    fn parse(raw: &str) -> Result<Self, AuthError> {
        match raw {
            "read-only" => Ok(Self::ReadOnly),
            "read-write" => Ok(Self::ReadWrite),
            other => Err(AuthError::Corrupt(format!("capability {other:?}"))),
        }
    }
}

/// Who a request acts for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Principal {
    /// The owner, through a browser session: may administer.
    Owner(SessionId),
    /// A mount device: file access only, never administration.
    Device(DeviceId),
}

/// Proof that a request was authenticated, produced only by [`Auth`]. It is
/// a [`WriteFence`]: a write commits only if the credential is still valid
/// (and allows writing) inside the commit transaction.
#[derive(Clone)]
pub struct Grant {
    principal: Principal,
    capability: Capability,
    idle_ms: i64,
    clock: Arc<dyn WallClock>,
}

impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant")
            .field("principal", &self.principal)
            .field("capability", &self.capability)
            .finish_non_exhaustive()
    }
}

impl Grant {
    pub fn principal(&self) -> Principal {
        self.principal
    }

    pub fn capability(&self) -> Capability {
        self.capability
    }

    pub fn can_write(&self) -> bool {
        self.capability == Capability::ReadWrite
    }

    /// The credential that holds the locks this grant creates.
    pub fn lock_holder(&self) -> LockHolder {
        match self.principal {
            Principal::Owner(id) => LockHolder::Session(id.get()),
            Principal::Device(id) => LockHolder::Device(id.get()),
        }
    }

    /// The actor for a namespace change by this grant, submitting `tokens`:
    /// the grant is re-checked as a fence, and it satisfies only the locks
    /// its own credential holds.
    pub fn actor(&self, tokens: Vec<LockToken>) -> Actor<'_> {
        Actor::holding(self, self.lock_holder(), tokens)
    }

    /// Only owner sessions administer hosts, accounts, policies, devices,
    /// and backups. A device credential never does.
    pub fn can_administer(&self) -> bool {
        matches!(self.principal, Principal::Owner(_))
    }

    /// Whether the credential was revoked or reached its absolute expiry
    /// (or the clock is unavailable). Unlike `still_valid`, an owner
    /// session's idle limit does not count: a download in progress is use.
    pub(crate) async fn ended(&self, conn: &mut SqliteConnection) -> Result<bool, sqlx::Error> {
        let Some(now) = self.clock.unix_ms() else {
            return Ok(true);
        };
        let live: Option<i64> = match self.principal {
            Principal::Owner(id) => {
                sqlx::query_scalar(
                    "SELECT 1 FROM sessions WHERE id = ? AND revoked_at_ms IS NULL \
                     AND absolute_expiry_ms > ?",
                )
                .bind(id.get())
                .bind(now)
                .fetch_optional(&mut *conn)
                .await?
            }
            Principal::Device(_) => return Ok(!self.still_valid(conn).await?),
        };
        Ok(live.is_none())
    }

    async fn still_valid(&self, conn: &mut SqliteConnection) -> Result<bool, sqlx::Error> {
        let Some(now) = self.clock.unix_ms() else {
            return Ok(false);
        };
        let valid: Option<i64> = match self.principal {
            Principal::Owner(id) => {
                sqlx::query_scalar(
                    "SELECT 1 FROM sessions WHERE id = ? AND revoked_at_ms IS NULL \
                     AND absolute_expiry_ms > ? AND last_seen_at_ms + ? > ?",
                )
                .bind(id.get())
                .bind(now)
                .bind(self.idle_ms)
                .bind(now)
                .fetch_optional(&mut *conn)
                .await?
            }
            Principal::Device(id) => {
                sqlx::query_scalar(
                    "SELECT 1 FROM devices WHERE id = ? AND revoked_at_ms IS NULL \
                     AND (expires_at_ms IS NULL OR expires_at_ms > ?)",
                )
                .bind(id.get())
                .bind(now)
                .fetch_optional(&mut *conn)
                .await?
            }
        };
        Ok(valid.is_some())
    }
}

impl WriteFence for Grant {
    fn check<'c>(
        &'c self,
        conn: &'c mut SqliteConnection,
    ) -> Pin<Box<dyn Future<Output = Result<(), FenceRejected>> + Send + 'c>> {
        Box::pin(async move {
            if !self.can_write() {
                return Err(FenceRejected::ReadOnly);
            }
            match self.still_valid(conn).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(FenceRejected::CredentialInvalid),
                Err(e) => Err(FenceRejected::Check(e.to_string())),
            }
        })
    }
}

/// A new browser session. The token is shown to the browser once, as a
/// cookie; only its hash is stored.
#[derive(Debug)]
pub struct NewSession {
    pub id: SessionId,
    pub token: SessionToken,
    pub absolute_expiry_ms: i64,
}

/// A new device credential. Show the app password once; only a verifier is
/// stored.
#[derive(Debug)]
pub struct NewDevice {
    pub device: DeviceInfo,
    pub password: AppPassword,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerInfo {
    pub username: String,
    pub created_at_ms: i64,
    pub password_changed_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: SessionId,
    pub created_at_ms: i64,
    pub last_seen_at_ms: i64,
    pub absolute_expiry_ms: i64,
    pub revoked: Option<(i64, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: DeviceId,
    pub label: String,
    pub capability: Capability,
    pub created_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub last_used_at_ms: Option<i64>,
    pub revoked: Option<(i64, String)>,
}

#[derive(Debug, Clone, Copy)]
enum Revoke {
    Session(SessionId),
    Device(DeviceId),
}

/// What a password reset ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetReport {
    pub sessions_revoked: u64,
    pub devices_revoked: u64,
}

fn validate_username(raw: &str) -> Result<String, AuthError> {
    let name: String = raw.nfc().collect();
    let chars = name.chars().count();
    if chars == 0 || chars > 64 {
        return Err(AuthError::InvalidUsername("must be 1 to 64 characters"));
    }
    if name.chars().any(char::is_control) {
        return Err(AuthError::InvalidUsername("contains control characters"));
    }
    if name.contains(':') {
        return Err(AuthError::InvalidUsername(
            "contains ':' (not allowed by HTTP Basic)",
        ));
    }
    if name.trim() != name {
        return Err(AuthError::InvalidUsername("starts or ends with whitespace"));
    }
    Ok(name)
}

fn validate_label(raw: &str) -> Result<String, AuthError> {
    let label: String = raw.trim().nfc().collect();
    let chars = label.chars().count();
    if chars == 0 || chars > 64 {
        return Err(AuthError::InvalidLabel("must be 1 to 64 characters"));
    }
    if label.chars().any(char::is_control) {
        return Err(AuthError::InvalidLabel("contains control characters"));
    }
    Ok(label)
}

fn millis(duration: Duration) -> Result<i64, AuthError> {
    i64::try_from(duration.as_millis()).map_err(|_| AuthError::InvalidPolicy("duration too long"))
}

type SessionRow = (i64, i64, i64, i64, Option<i64>, Option<String>);

type DeviceRow = (
    i64,
    String,
    String,
    i64,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

fn device_info(row: DeviceRow) -> Result<DeviceInfo, AuthError> {
    let (id, label, capability, created, expires, used, revoked_at, reason) = row;
    Ok(DeviceInfo {
        id: DeviceId::new(id),
        label,
        capability: Capability::parse(&capability)?,
        created_at_ms: created,
        expires_at_ms: expires,
        last_used_at_ms: used,
        revoked: revoked_at.zip(reason),
    })
}

/// The authentication service over one metadata store.
#[derive(Clone)]
pub struct Auth {
    writer: SqlitePool,
    reader: SqlitePool,
    clock: Arc<dyn WallClock>,
    policy: AuthPolicy,
    hasher: Hasher,
    /// A hash checked when no owner matches, so a wrong username costs as
    /// much as a wrong password.
    decoy: Arc<OnceCell<String>>,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl Auth {
    pub fn new(
        store: &MetadataStore,
        clock: Arc<dyn WallClock>,
        policy: AuthPolicy,
    ) -> Result<Self, AuthError> {
        if policy.session_idle.is_zero() || policy.session_absolute < policy.session_idle {
            return Err(AuthError::InvalidPolicy(
                "idle must be positive and at most the absolute lifetime",
            ));
        }
        millis(policy.session_absolute)?;
        millis(policy.touch_interval)?;
        if policy.max_sessions == 0 || policy.max_devices == 0 {
            return Err(AuthError::InvalidPolicy("limits must be positive"));
        }
        if !(1..=16).contains(&policy.concurrent_hashes) {
            return Err(AuthError::InvalidPolicy(
                "concurrent hashes must be 1 to 16",
            ));
        }
        Ok(Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
            clock,
            policy,
            hasher: Hasher::new(policy.concurrent_hashes),
            decoy: Arc::new(OnceCell::new()),
        })
    }

    fn now(&self) -> Result<i64, AuthError> {
        self.clock.unix_ms().ok_or(AuthError::Clock)
    }

    pub fn policy(&self) -> AuthPolicy {
        self.policy
    }

    fn grant(&self, principal: Principal, capability: Capability) -> Result<Grant, AuthError> {
        Ok(Grant {
            principal,
            capability,
            idle_ms: millis(self.policy.session_idle)?,
            clock: Arc::clone(&self.clock),
        })
    }

    // ------------------------------------------------------------ owner

    pub async fn owner(&self) -> Result<Option<OwnerInfo>, AuthError> {
        let row: Option<(String, i64, i64)> = sqlx::query_as(
            "SELECT username, created_at_ms, password_changed_at_ms FROM owner WHERE singleton = 1",
        )
        .fetch_optional(&self.reader)
        .await?;
        Ok(row.map(|(username, created, changed)| OwnerInfo {
            username,
            created_at_ms: created,
            password_changed_at_ms: changed,
        }))
    }

    /// Creates the single owner. A local operator action (CLI): there is no
    /// network setup endpoint and no default password.
    pub async fn create_owner(&self, username: &str, password: &Password) -> Result<(), AuthError> {
        let username = validate_username(username)?;
        if self.owner().await?.is_some() {
            return Err(AuthError::AlreadyInitialized);
        }
        // Hash outside the transaction: never hold the write lock for it.
        let hash = self.hasher.hash(password).await?;
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let inserted = sqlx::query(
                    "INSERT INTO owner (singleton, username, password_hash, created_at_ms, \
                     password_changed_at_ms) VALUES (1, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
                )
                .bind(&username)
                .bind(&hash)
                .bind(now)
                .bind(now)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                if inserted == 0 {
                    return Err(AuthError::AlreadyInitialized);
                }
                Ok(())
            },
        )
        .await
    }

    /// Sets a new owner password (a local operator action) and ends every
    /// session and device credential: they must log in and enroll again.
    pub async fn reset_password(&self, password: &Password) -> Result<ResetReport, AuthError> {
        if self.owner().await?.is_none() {
            return Err(AuthError::NotInitialized);
        }
        let hash = self.hasher.hash(password).await?;
        let now = self.now()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let updated = sqlx::query(
                    "UPDATE owner SET password_hash = ?, password_changed_at_ms = ? \
                     WHERE singleton = 1",
                )
                .bind(&hash)
                .bind(now)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                if updated == 0 {
                    return Err(AuthError::NotInitialized);
                }
                let sessions_revoked = sqlx::query(
                    "UPDATE sessions SET revoked_at_ms = ?, revoked_reason = 'password-reset' \
                     WHERE revoked_at_ms IS NULL",
                )
                .bind(now)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                let devices_revoked = sqlx::query(
                    "UPDATE devices SET revoked_at_ms = ?, revoked_reason = 'password-reset' \
                     WHERE revoked_at_ms IS NULL",
                )
                .bind(now)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                Ok(ResetReport {
                    sessions_revoked,
                    devices_revoked,
                })
            },
        )
        .await
    }

    /// Checks the owner's username and password. Every failure costs one
    /// password hash and returns [`AuthError::InvalidCredentials`].
    async fn check_owner(&self, username: &str, password: &Password) -> Result<(), AuthError> {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT username, password_hash FROM owner WHERE singleton = 1")
                .fetch_optional(&self.reader)
                .await?;
        let username: String = username.nfc().collect();
        match row {
            Some((name, hash)) if name == username => {
                if self.hasher.verify(password, &hash).await? {
                    Ok(())
                } else {
                    Err(AuthError::InvalidCredentials)
                }
            }
            _ => {
                let decoy = self
                    .decoy
                    .get_or_try_init(|| async {
                        let filler = Password::attempt("decoy password, never valid");
                        self.hasher.hash(&filler).await
                    })
                    .await?;
                self.hasher.verify(password, decoy).await?;
                Err(AuthError::InvalidCredentials)
            }
        }
    }

    // ------------------------------------------------------------ sessions

    /// Logs the owner in with a fresh session. Sessions beyond the limit end,
    /// least recently used first; long-dead session rows are pruned.
    pub async fn login(
        &self,
        username: &str,
        password: &Password,
    ) -> Result<NewSession, AuthError> {
        self.check_owner(username, password).await?;
        let token = SessionToken::generate()?;
        let hash = token.lookup_hash();
        let now = self.now()?;
        let idle = millis(self.policy.session_idle)?;
        let absolute = now
            .checked_add(millis(self.policy.session_absolute)?)
            .ok_or(AuthError::Clock)?;
        let keep = i64::from(self.policy.max_sessions) - 1;
        let id = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query(
                    "UPDATE sessions SET revoked_at_ms = ?, revoked_reason = 'limit' \
                     WHERE id IN (SELECT id FROM sessions WHERE revoked_at_ms IS NULL \
                     AND absolute_expiry_ms > ? AND last_seen_at_ms + ? > ? \
                     ORDER BY last_seen_at_ms DESC, id DESC LIMIT -1 OFFSET ?)",
                )
                .bind(now)
                .bind(now)
                .bind(idle)
                .bind(now)
                .bind(keep)
                .execute(&mut *conn)
                .await?;
                // Rows dead for a full idle period carry no information the
                // owner needs; keep the table bounded.
                sqlx::query(
                    "DELETE FROM sessions WHERE (revoked_at_ms IS NOT NULL AND revoked_at_ms + ? < ?) \
                     OR absolute_expiry_ms + ? < ? OR last_seen_at_ms + 2 * ? < ?",
                )
                .bind(idle)
                .bind(now)
                .bind(idle)
                .bind(now)
                .bind(idle)
                .bind(now)
                .execute(&mut *conn)
                .await?;
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO sessions (token_hash, created_at_ms, last_seen_at_ms, \
                     absolute_expiry_ms) VALUES (?, ?, ?, ?) RETURNING id",
                )
                .bind(&hash[..])
                .bind(now)
                .bind(now)
                .bind(absolute)
                .fetch_one(&mut *conn)
                .await?;
                Ok::<_, AuthError>(id)
            },
        )
        .await?;
        Ok(NewSession {
            id: SessionId::new(id),
            token,
            absolute_expiry_ms: absolute,
        })
    }

    /// Authenticates a browser request by its session cookie.
    pub async fn session(&self, token: &SessionToken) -> Result<Grant, AuthError> {
        let now = self.now()?;
        let idle = millis(self.policy.session_idle)?;
        let row: Option<(i64, i64)> = sqlx::query_as(
            "SELECT id, last_seen_at_ms FROM sessions WHERE token_hash = ? \
             AND revoked_at_ms IS NULL AND absolute_expiry_ms > ? AND last_seen_at_ms + ? > ?",
        )
        .bind(&token.lookup_hash()[..])
        .bind(now)
        .bind(idle)
        .bind(now)
        .fetch_optional(&self.reader)
        .await?;
        let (id, last_seen) = row.ok_or(AuthError::InvalidCredentials)?;
        if now - last_seen >= millis(self.policy.touch_interval)? {
            sqlx::query(
                "UPDATE sessions SET last_seen_at_ms = max(last_seen_at_ms, ?) \
                 WHERE id = ? AND revoked_at_ms IS NULL",
            )
            .bind(now)
            .bind(id)
            .execute(&self.writer)
            .await?;
        }
        self.grant(Principal::Owner(SessionId::new(id)), Capability::ReadWrite)
    }

    /// Ends the session holding `token`. Unknown or ended tokens are fine.
    pub async fn logout(&self, token: &SessionToken) -> Result<(), AuthError> {
        let now = self.now()?;
        sqlx::query(
            "UPDATE sessions SET revoked_at_ms = ?, revoked_reason = 'logout' \
             WHERE token_hash = ? AND revoked_at_ms IS NULL",
        )
        .bind(now)
        .bind(&token.lookup_hash()[..])
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    pub async fn revoke_session(&self, id: SessionId) -> Result<(), AuthError> {
        self.revoke(Revoke::Session(id))
            .await?
            .then_some(())
            .ok_or(AuthError::SessionNotFound(id))
    }

    /// Ends every session except `keep` (the caller's own, if any).
    pub async fn revoke_other_sessions(&self, keep: Option<SessionId>) -> Result<u64, AuthError> {
        let now = self.now()?;
        Ok(sqlx::query(
            "UPDATE sessions SET revoked_at_ms = ?, revoked_reason = 'revoked' \
             WHERE revoked_at_ms IS NULL AND id IS NOT ?",
        )
        .bind(now)
        .bind(keep.map(SessionId::get))
        .execute(&self.writer)
        .await?
        .rows_affected())
    }

    pub async fn sessions(&self) -> Result<Vec<SessionInfo>, AuthError> {
        let rows: Vec<SessionRow> = sqlx::query_as(
            "SELECT id, created_at_ms, last_seen_at_ms, absolute_expiry_ms, revoked_at_ms, \
             revoked_reason FROM sessions ORDER BY id",
        )
        .fetch_all(&self.reader)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, created, seen, absolute, revoked_at, reason)| SessionInfo {
                    id: SessionId::new(id),
                    created_at_ms: created,
                    last_seen_at_ms: seen,
                    absolute_expiry_ms: absolute,
                    revoked: revoked_at.zip(reason),
                },
            )
            .collect())
    }

    /// Revokes one credential if it is not already revoked; false if it
    /// does not exist. Already revoked counts as done.
    async fn revoke(&self, target: Revoke) -> Result<bool, AuthError> {
        let now = self.now()?;
        let (update, exists, id) = match target {
            Revoke::Session(id) => (
                "UPDATE sessions SET revoked_at_ms = ?, revoked_reason = 'revoked' \
                 WHERE id = ? AND revoked_at_ms IS NULL",
                "SELECT 1 FROM sessions WHERE id = ?",
                id.get(),
            ),
            Revoke::Device(id) => (
                "UPDATE devices SET revoked_at_ms = ?, revoked_reason = 'revoked' \
                 WHERE id = ? AND revoked_at_ms IS NULL",
                "SELECT 1 FROM devices WHERE id = ?",
                id.get(),
            ),
        };
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query(update)
                    .bind(now)
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
                let found: Option<i64> = sqlx::query_scalar(exists)
                    .bind(id)
                    .fetch_optional(&mut *conn)
                    .await?;
                Ok::<_, AuthError>(found.is_some())
            },
        )
        .await
    }

    // ------------------------------------------------------------ devices

    /// Creates a named device credential. Show the returned app password
    /// once; it cannot be retrieved later.
    pub async fn create_device(
        &self,
        label: &str,
        capability: Capability,
        expires_at_ms: Option<i64>,
    ) -> Result<NewDevice, AuthError> {
        let label = validate_label(label)?;
        let now = self.now()?;
        if expires_at_ms.is_some_and(|at| at <= now) {
            return Err(AuthError::InvalidExpiry);
        }
        let max = i64::from(self.policy.max_devices);
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let active: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM devices WHERE revoked_at_ms IS NULL \
                     AND (expires_at_ms IS NULL OR expires_at_ms > ?)",
                )
                .bind(now)
                .fetch_one(&mut *conn)
                .await?;
                if active >= max {
                    return Err(AuthError::TooManyDevices(self.policy.max_devices));
                }
                // The id is part of the verifier. Ids are never reused:
                // device rows are never deleted.
                let id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) + 1 FROM devices")
                    .fetch_one(&mut *conn)
                    .await?;
                let password = AppPassword::generate(DeviceId::new(id))?;
                sqlx::query(
                    "INSERT INTO devices (id, label, capability, verifier, created_at_ms, \
                     expires_at_ms) VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(id)
                .bind(&label)
                .bind(capability.as_str())
                .bind(&password.verifier()[..])
                .bind(now)
                .bind(expires_at_ms)
                .execute(&mut *conn)
                .await?;
                Ok(NewDevice {
                    device: DeviceInfo {
                        id: DeviceId::new(id),
                        label: label.clone(),
                        capability,
                        created_at_ms: now,
                        expires_at_ms,
                        last_used_at_ms: None,
                        revoked: None,
                    },
                    password,
                })
            },
        )
        .await
    }

    pub async fn devices(&self) -> Result<Vec<DeviceInfo>, AuthError> {
        let rows: Vec<DeviceRow> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok::<_, AuthError>(
                    sqlx::query_as(
                        "SELECT id, label, capability, created_at_ms, expires_at_ms, \
                         last_used_at_ms, revoked_at_ms, revoked_reason FROM devices ORDER BY id",
                    )
                    .fetch_all(&mut *conn)
                    .await?,
                )
            },
        )
        .await?;
        rows.into_iter().map(device_info).collect()
    }

    pub async fn revoke_device(&self, id: DeviceId) -> Result<(), AuthError> {
        self.revoke(Revoke::Device(id))
            .await?
            .then_some(())
            .ok_or(AuthError::DeviceNotFound(id))
    }

    pub async fn revoke_all_devices(&self) -> Result<u64, AuthError> {
        let now = self.now()?;
        Ok(sqlx::query(
            "UPDATE devices SET revoked_at_ms = ?, revoked_reason = 'revoked' \
             WHERE revoked_at_ms IS NULL",
        )
        .bind(now)
        .execute(&self.writer)
        .await?
        .rows_affected())
    }

    /// Authenticates a mount request: HTTP Basic with the owner's username
    /// and a device app password (never the owner password).
    pub async fn device(&self, username: &str, password: &str) -> Result<Grant, AuthError> {
        let Some(app) = AppPassword::parse(password) else {
            return Err(AuthError::InvalidCredentials);
        };
        let now = self.now()?;
        let row: Option<(String, Vec<u8>, String, Option<i64>)> = sqlx::query_as(
            "SELECT o.username, d.verifier, d.capability, d.last_used_at_ms \
             FROM devices d, owner o WHERE d.id = ? AND o.singleton = 1 \
             AND d.revoked_at_ms IS NULL AND (d.expires_at_ms IS NULL OR d.expires_at_ms > ?)",
        )
        .bind(app.id().get())
        .bind(now)
        .fetch_optional(&self.reader)
        .await?;
        let username: String = username.nfc().collect();
        let Some((owner, verifier, capability, last_used)) = row else {
            return Err(AuthError::InvalidCredentials);
        };
        // Check the secret even if the username is wrong: same cost.
        let secret_ok = app.matches(&verifier);
        if !secret_ok || owner != username {
            return Err(AuthError::InvalidCredentials);
        }
        let capability = Capability::parse(&capability)?;
        let touch = millis(self.policy.touch_interval)?;
        if last_used.is_none_or(|used| now - used >= touch) {
            sqlx::query(
                "UPDATE devices SET last_used_at_ms = max(coalesce(last_used_at_ms, 0), ?) \
                 WHERE id = ? AND revoked_at_ms IS NULL",
            )
            .bind(now)
            .bind(app.id().get())
            .execute(&self.writer)
            .await?;
        }
        self.grant(Principal::Device(app.id()), capability)
    }

    /// Re-checks a grant now (for long-running reads and new requests).
    pub async fn still_valid(&self, grant: &Grant) -> Result<bool, AuthError> {
        let mut conn = self.reader.acquire().await?;
        Ok(grant.still_valid(&mut conn).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames_and_labels_are_validated() {
        assert!(validate_username("owner").is_ok());
        for bad in ["", "a:b", " owner", "owner ", "o\u{0}", &"x".repeat(65)] {
            assert!(validate_username(bad).is_err(), "{bad:?}");
        }
        assert_eq!(validate_label("  laptop ").ok().as_deref(), Some("laptop"));
        for bad in ["", "   ", "a\nb", &"x".repeat(65)] {
            assert!(validate_label(bad).is_err(), "{bad:?}");
        }
    }
}
