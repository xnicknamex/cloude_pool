//! Persistent registry of hosts and their storage accounts.
//!
//! Hosts have independent account counts. A localdisk account's root must be
//! a distinct existing directory: two accounts never share or nest roots,
//! because "distinct accounts" must be physically distinct. No root may
//! contain, or lie inside, the state directory, which holds the metadata
//! database that the accounts' contents depend on.
//!
//! Only `active` and `disabled` can be set here. Draining, declaring loss,
//! and removal need the safety checks of later milestones (M5/M6).

use std::path::{Path, PathBuf};

use sqlx::{SqliteConnection, SqlitePool};
use unicode_normalization::UnicodeNormalization;

use cloude_pool_backend::{BackendPlugin, OpenError, Settings};

use super::BackendError;
use super::localdisk::{LOCALDISK, LocalDisk, LocalDiskConfig, LocalDiskPlugin};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, MetadataStore, TransactionError, in_transaction};

/// Maximum label length in characters.
pub const MAX_LABEL_CHARS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostId(i64);

impl HostId {
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> i64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountId(i64);

impl AccountId {
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> i64 {
        self.0
    }
}

/// Administrative lifecycle, independent of auth, reachability, and capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lifecycle {
    Active,
    Disabled,
    Draining,
    DeclaredLost,
    Removed,
}

impl Lifecycle {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
            Self::Draining => "draining",
            Self::DeclaredLost => "declared_lost",
            Self::Removed => "removed",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "active" => Self::Active,
            "disabled" => Self::Disabled,
            "draining" => Self::Draining,
            "declared_lost" => Self::DeclaredLost,
            "removed" => Self::Removed,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub id: HostId,
    pub label: String,
    pub failure_domain: String,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountBackend {
    LocalDisk(LocalDiskConfig),
}

impl AccountBackend {
    /// The id of the plugin that opens this account, as stored.
    pub fn plugin_id(&self) -> &'static str {
        match self {
            Self::LocalDisk(_) => LOCALDISK.info().id,
        }
    }

    /// What the plugin's `open` gets: storage identity, layout, settings.
    pub fn stored_parts(&self) -> Result<(String, u32, Settings), RegistryError> {
        match self {
            Self::LocalDisk(config) => Ok(LocalDiskPlugin::stored_parts(config)?),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: AccountId,
    pub host_id: HostId,
    pub label: String,
    pub lifecycle: Lifecycle,
    pub backend: AccountBackend,
    pub created_at_ms: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("invalid label {label:?}: {reason}")]
    InvalidLabel { label: String, reason: &'static str },
    #[error("a host labeled {0:?} already exists")]
    HostExists(String),
    #[error("host {0:?} already has an account labeled {1:?}")]
    AccountExists(HostId, String),
    #[error("host {0:?} does not exist")]
    HostNotFound(HostId),
    #[error("account {0:?} does not exist")]
    AccountNotFound(AccountId),
    #[error("invalid account root {}: {reason}", .root.display())]
    InvalidRoot { root: PathBuf, reason: &'static str },
    #[error("account root {} overlaps the root of account {other:?}", .root.display())]
    RootOverlaps { root: PathBuf, other: AccountId },
    #[error("limit {0} is out of range")]
    InvalidLimit(u64),
    #[error("account {id:?} is {from:?}; only active and disabled accounts can be toggled")]
    InvalidTransition { id: AccountId, from: Lifecycle },
    #[error("system clock is before the Unix epoch or out of range")]
    Clock,
    #[error("account backend: {0}")]
    Backend(#[from] BackendError),
    #[error("account {account:?} uses plugin {plugin:?}, which this build does not contain")]
    PluginMissing { account: AccountId, plugin: String },
    #[error("account {account:?} cannot be opened: {source}")]
    Open {
        account: AccountId,
        #[source]
        source: OpenError,
    },
    #[error("metadata database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("metadata is inconsistent: {0}")]
    Corrupt(String),
    #[error("{original} (rollback also failed: {rollback})")]
    RollbackFailed {
        original: Box<RegistryError>,
        rollback: sqlx::Error,
    },
}

impl TransactionError for RegistryError {
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self {
        Self::RollbackFailed {
            original: Box::new(original),
            rollback,
        }
    }
}

/// Validates a label and returns its case-insensitive uniqueness key.
fn label_key(label: &str) -> Result<String, RegistryError> {
    let invalid = |reason| RegistryError::InvalidLabel {
        label: label.to_owned(),
        reason,
    };
    let chars = label.chars().count();
    if chars == 0 {
        return Err(invalid("empty"));
    }
    if chars > MAX_LABEL_CHARS {
        return Err(invalid("longer than 64 characters"));
    }
    if label.chars().any(char::is_control) {
        return Err(invalid("contains a control character"));
    }
    if label.trim() != label {
        return Err(invalid("leading or trailing whitespace"));
    }
    let lowered = label.nfc().collect::<String>().to_lowercase();
    Ok(lowered.nfc().collect())
}

fn now_ms() -> Result<i64, RegistryError> {
    crate::clock::unix_now_ms().ok_or(RegistryError::Clock)
}

fn to_sql(limit: Option<u64>) -> Result<Option<i64>, RegistryError> {
    limit
        .map(|v| i64::try_from(v).map_err(|_| RegistryError::InvalidLimit(v)))
        .transpose()
}

fn from_sql(value: Option<i64>, what: &str) -> Result<Option<u64>, RegistryError> {
    value
        .map(|v| u64::try_from(v).map_err(|_| RegistryError::Corrupt(format!("negative {what}"))))
        .transpose()
}

#[derive(sqlx::FromRow)]
struct HostRow {
    id: i64,
    label: String,
    failure_domain: String,
    created_at_ms: i64,
}

impl From<HostRow> for Host {
    fn from(row: HostRow) -> Self {
        Self {
            id: HostId(row.id),
            label: row.label,
            failure_domain: row.failure_domain,
            created_at_ms: row.created_at_ms,
        }
    }
}

#[derive(sqlx::FromRow)]
struct AccountRow {
    id: i64,
    host_id: i64,
    label: String,
    lifecycle: String,
    backend: String,
    localdisk_root: Option<String>,
    localdisk_quota_bytes: Option<i64>,
    localdisk_max_objects: Option<i64>,
    localdisk_max_object_bytes: Option<i64>,
    created_at_ms: i64,
}

impl TryFrom<AccountRow> for Account {
    type Error = RegistryError;

    fn try_from(row: AccountRow) -> Result<Self, RegistryError> {
        let lifecycle = Lifecycle::parse(&row.lifecycle)
            .ok_or_else(|| RegistryError::Corrupt(format!("lifecycle {:?}", row.lifecycle)))?;
        let backend = match (row.backend.as_str(), row.localdisk_root) {
            ("localdisk", Some(root)) => AccountBackend::LocalDisk(LocalDiskConfig {
                root: PathBuf::from(root),
                quota_bytes: from_sql(row.localdisk_quota_bytes, "quota")?,
                max_objects: from_sql(row.localdisk_max_objects, "object limit")?,
                max_object_bytes: from_sql(row.localdisk_max_object_bytes, "object size limit")?,
            }),
            (other, _) => return Err(RegistryError::Corrupt(format!("backend {other:?}"))),
        };
        Ok(Self {
            id: AccountId(row.id),
            host_id: HostId(row.host_id),
            label: row.label,
            lifecycle,
            backend,
            created_at_ms: row.created_at_ms,
        })
    }
}

async fn host_by_id(conn: &mut SqliteConnection, id: HostId) -> Result<Host, RegistryError> {
    sqlx::query_as::<_, HostRow>(
        "SELECT id, label, failure_domain, created_at_ms FROM hosts WHERE id = ?",
    )
    .bind(id.0)
    .fetch_optional(&mut *conn)
    .await?
    .map(Host::from)
    .ok_or(RegistryError::HostNotFound(id))
}

async fn account_by_id(
    conn: &mut SqliteConnection,
    id: AccountId,
) -> Result<Account, RegistryError> {
    sqlx::query_as::<_, AccountRow>(
        "SELECT id, host_id, label, lifecycle, backend, localdisk_root, \
         localdisk_quota_bytes, localdisk_max_objects, localdisk_max_object_bytes, created_at_ms \
         FROM accounts WHERE id = ?",
    )
    .bind(id.0)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(RegistryError::AccountNotFound(id))?
    .try_into()
}

/// Host and account registry over a [`MetadataStore`].
#[derive(Debug, Clone)]
pub struct Registry {
    writer: SqlitePool,
    reader: SqlitePool,
    state_dir: PathBuf,
}

impl Registry {
    pub fn new(store: &MetadataStore) -> Self {
        Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
            state_dir: store.state_dir().to_path_buf(),
        }
    }

    pub async fn create_host(
        &self,
        label: &str,
        failure_domain: &str,
    ) -> Result<Host, RegistryError> {
        let key = label_key(label)?;
        label_key(failure_domain)?;
        let now = now_ms()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let taken: Option<i64> =
                    sqlx::query_scalar("SELECT id FROM hosts WHERE label_key = ?")
                        .bind(&key)
                        .fetch_optional(&mut *conn)
                        .await?;
                if taken.is_some() {
                    return Err(RegistryError::HostExists(label.to_owned()));
                }
                let row = sqlx::query_as::<_, HostRow>(
                    "INSERT INTO hosts (label, label_key, failure_domain, created_at_ms) \
                 VALUES (?, ?, ?, ?) RETURNING id, label, failure_domain, created_at_ms",
                )
                .bind(label)
                .bind(&key)
                .bind(failure_domain)
                .bind(now)
                .fetch_one(&mut *conn)
                .await?;
                Ok(Host::from(row))
            },
        )
        .await
    }

    pub async fn hosts(&self) -> Result<Vec<Host>, RegistryError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let rows = sqlx::query_as::<_, HostRow>(
                    "SELECT id, label, failure_domain, created_at_ms FROM hosts ORDER BY id",
                )
                .fetch_all(&mut *conn)
                .await?;
                Ok(rows.into_iter().map(Host::from).collect())
            },
        )
        .await
    }

    pub async fn host(&self, id: HostId) -> Result<Host, RegistryError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| host_by_id(conn, id).await,
        )
        .await
    }

    /// Canonical form of a new localdisk root, checked against the state
    /// directory. Filesystem work happens here, before any transaction.
    fn canonical_root(&self, root: &Path) -> Result<PathBuf, RegistryError> {
        let invalid = |reason| RegistryError::InvalidRoot {
            root: root.to_path_buf(),
            reason,
        };
        if !root.is_absolute() {
            return Err(invalid("not absolute"));
        }
        let canonical = root
            .canonicalize()
            .map_err(|_| invalid("does not exist or is unreadable"))?;
        if !canonical.is_dir() {
            return Err(invalid("not a directory"));
        }
        if canonical.to_str().is_none() {
            return Err(invalid("not valid UTF-8"));
        }
        let state = self
            .state_dir
            .canonicalize()
            .map_err(|_| invalid("the state directory cannot be resolved"))?;
        if canonical.starts_with(&state) || state.starts_with(&canonical) {
            return Err(invalid("overlaps the state directory"));
        }
        Ok(canonical)
    }

    /// Adds a localdisk account. The root must be an existing directory that
    /// no other account's root equals, contains, or lies within.
    pub async fn add_localdisk_account(
        &self,
        host: HostId,
        label: &str,
        config: LocalDiskConfig,
    ) -> Result<Account, RegistryError> {
        let key = label_key(label)?;
        let root = self.canonical_root(&config.root)?;
        let root_text = root
            .to_str()
            .ok_or_else(|| RegistryError::Corrupt("root lost UTF-8".into()))?
            .to_owned();
        if config.max_object_bytes == Some(0) {
            return Err(RegistryError::InvalidLimit(0));
        }
        let quota = to_sql(config.quota_bytes)?;
        let max_objects = to_sql(config.max_objects)?;
        let max_object_bytes = to_sql(config.max_object_bytes)?;
        let now = now_ms()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                host_by_id(conn, host).await?;
                let taken: Option<i64> = sqlx::query_scalar(
                    "SELECT id FROM accounts WHERE host_id = ? AND label_key = ?",
                )
                .bind(host.0)
                .bind(&key)
                .fetch_optional(&mut *conn)
                .await?;
                if taken.is_some() {
                    return Err(RegistryError::AccountExists(host, label.to_owned()));
                }
                let roots: Vec<(i64, String)> = sqlx::query_as(
                    "SELECT id, localdisk_root FROM accounts WHERE localdisk_root IS NOT NULL",
                )
                .fetch_all(&mut *conn)
                .await?;
                for (id, other) in roots {
                    let other = Path::new(&other);
                    if root.starts_with(other) || other.starts_with(&root) {
                        return Err(RegistryError::RootOverlaps {
                            root: root.clone(),
                            other: AccountId(id),
                        });
                    }
                }
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO accounts (host_id, label, label_key, backend, localdisk_root, \
                 localdisk_quota_bytes, localdisk_max_objects, localdisk_max_object_bytes, \
                 created_at_ms) VALUES (?, ?, ?, 'localdisk', ?, ?, ?, ?, ?) RETURNING id",
                )
                .bind(host.0)
                .bind(label)
                .bind(&key)
                .bind(&root_text)
                .bind(quota)
                .bind(max_objects)
                .bind(max_object_bytes)
                .bind(now)
                .fetch_one(&mut *conn)
                .await?;
                account_by_id(conn, AccountId(id)).await
            },
        )
        .await
    }

    /// Accounts of one host in creation order.
    pub async fn accounts(&self, host: HostId) -> Result<Vec<Account>, RegistryError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                host_by_id(conn, host).await?;
                let rows = sqlx::query_as::<_, AccountRow>(
                    "SELECT id, host_id, label, lifecycle, backend, localdisk_root, \
                 localdisk_quota_bytes, localdisk_max_objects, localdisk_max_object_bytes, \
                 created_at_ms FROM accounts WHERE host_id = ? ORDER BY id",
                )
                .bind(host.0)
                .fetch_all(&mut *conn)
                .await?;
                rows.into_iter().map(Account::try_from).collect()
            },
        )
        .await
    }

    pub async fn account(&self, id: AccountId) -> Result<Account, RegistryError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| account_by_id(conn, id).await,
        )
        .await
    }

    /// Switches an account between `active` and `disabled`.
    pub async fn set_account_enabled(
        &self,
        id: AccountId,
        enabled: bool,
    ) -> Result<Account, RegistryError> {
        let target = if enabled {
            Lifecycle::Active
        } else {
            Lifecycle::Disabled
        };
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let account = account_by_id(conn, id).await?;
                if !matches!(account.lifecycle, Lifecycle::Active | Lifecycle::Disabled) {
                    return Err(RegistryError::InvalidTransition {
                        id,
                        from: account.lifecycle,
                    });
                }
                sqlx::query("UPDATE accounts SET lifecycle = ? WHERE id = ?")
                    .bind(target.as_str())
                    .bind(id.0)
                    .execute(&mut *conn)
                    .await?;
                account_by_id(conn, id).await
            },
        )
        .await
    }

    /// Opens the backend of a localdisk account.
    pub async fn open_localdisk(&self, account: &Account) -> Result<LocalDisk, RegistryError> {
        let AccountBackend::LocalDisk(config) = &account.backend;
        Ok(LocalDisk::open(config.clone()).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_validated_and_case_insensitive() {
        assert_eq!(label_key("Host A").ok(), Some("host a".into()));
        assert_eq!(label_key("ÄCCOUNT").ok(), label_key("äccount").ok());
        for bad in ["", " a", "a ", "a\nb", &"x".repeat(65)] {
            assert!(label_key(bad).is_err(), "{bad:?}");
        }
        assert!(label_key(&"é".repeat(64)).is_ok());
    }

    #[test]
    fn lifecycle_names_round_trip() {
        for l in [
            Lifecycle::Active,
            Lifecycle::Disabled,
            Lifecycle::Draining,
            Lifecycle::DeclaredLost,
            Lifecycle::Removed,
        ] {
            assert_eq!(Lifecycle::parse(l.as_str()), Some(l));
        }
        assert_eq!(Lifecycle::parse("lost"), None);
    }
}
