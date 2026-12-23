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
use std::sync::Arc;

use sqlx::{SqliteConnection, SqlitePool};
use unicode_normalization::UnicodeNormalization;

use cloude_pool_backend::{
    AccountConfig, BackendPlugin, FieldError, Secret, Settings, secret_field,
};

use super::localdisk::{LOCALDISK, LocalDisk, LocalDiskConfig, LocalDiskPlugin};
use super::{Backend, BackendError};
use crate::audit;
use crate::keys::KeyError;
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, MetadataStore, TransactionError, in_transaction};
use crate::secrets::SecretVault;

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
    /// An account of any other plugin, compiled in or not.
    Plugin {
        plugin_id: String,
        config: PluginConfig,
    },
}

/// What is stored about a plugin account. A missing or damaged
/// configuration is a fact about this account only: it makes the account
/// unavailable and never fails the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginConfig {
    Stored(StoredConfig),
    Missing,
    Invalid(&'static str),
}

/// A plugin account's identity and settings, as `open` gets them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredConfig {
    pub storage_identity: String,
    pub layout: u32,
    pub settings: Settings,
    /// The provider's principal; `None` until confirmed.
    pub provider_account: Option<String>,
}

impl AccountBackend {
    /// The id of the plugin that opens this account, as stored.
    pub fn plugin_id(&self) -> &str {
        match self {
            Self::LocalDisk(_) => LOCALDISK.info().id,
            Self::Plugin { plugin_id, .. } => plugin_id,
        }
    }

    /// What the plugin's `open` gets.
    pub fn config(&self) -> Result<PluginConfig, RegistryError> {
        match self {
            Self::LocalDisk(config) => {
                let (storage_identity, layout, settings) = LocalDiskPlugin::stored_parts(config)?;
                Ok(PluginConfig::Stored(StoredConfig {
                    storage_identity,
                    layout,
                    settings,
                    provider_account: None,
                }))
            }
            Self::Plugin { config, .. } => Ok(config.clone()),
        }
    }
}

/// Settings as stored: form-encoded pairs in key order, so equal settings
/// have equal text.
fn settings_to_text(settings: &Settings) -> Result<String, RegistryError> {
    serde_urlencoded::to_string(settings.iter().collect::<Vec<_>>())
        .map_err(|e| RegistryError::Corrupt(format!("settings: {e}")))
}

/// `None` unless `text` is exactly what [`settings_to_text`] writes.
fn settings_from_text(text: &str) -> Option<Settings> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(text).ok()?;
    let settings = pairs
        .into_iter()
        .fold(Settings::new(), |s, (key, value)| s.with(key, value));
    (settings_to_text(&settings).ok()? == text).then_some(settings)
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
    #[error("account {0:?} is not a localdisk account")]
    NotLocalDisk(AccountId),
    #[error("plugin id {id:?} is invalid: {reason}")]
    InvalidPluginId { id: String, reason: &'static str },
    #[error("invalid account configuration: {0:?}")]
    InvalidConfiguration(Vec<FieldError>),
    #[error("account {other:?} already uses this storage")]
    StorageInUse { other: AccountId },
    #[error("account {0:?} reports no provider account")]
    NoProviderAccount(AccountId),
    #[error("account {0:?} now reaches another provider account than the confirmed one")]
    ProviderAccountChanged(AccountId),
    #[error("account {other:?} already uses this provider account")]
    ProviderAccountInUse { other: AccountId },
    #[error("a credential can be stored only once the data key exists")]
    NoDataKey,
    #[error("credential: {0}")]
    Secret(#[from] KeyError),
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
    storage_identity: Option<String>,
    layout: Option<i64>,
    provider_account: Option<String>,
    settings: Option<String>,
}

/// Every account column of [`AccountRow`], followed by `$tail`.
macro_rules! select_accounts {
    ($tail:literal) => {
        concat!(
            "SELECT a.id, a.host_id, a.label, a.lifecycle, a.backend, a.localdisk_root, \
             a.localdisk_quota_bytes, a.localdisk_max_objects, a.localdisk_max_object_bytes, \
             a.created_at_ms, s.storage_identity, s.layout, s.provider_account, t.settings \
             FROM accounts a LEFT JOIN account_storage s ON s.account_id = a.id \
             LEFT JOIN account_settings t ON t.account_id = a.id ",
            $tail
        )
    };
}

impl AccountRow {
    fn plugin_config(&self) -> PluginConfig {
        let (Some(identity), Some(layout), Some(settings)) =
            (&self.storage_identity, self.layout, &self.settings)
        else {
            return PluginConfig::Missing;
        };
        let Ok(layout) = u32::try_from(layout) else {
            return PluginConfig::Invalid("layout is out of range");
        };
        let Some(settings) = settings_from_text(settings) else {
            return PluginConfig::Invalid("settings are not in canonical form");
        };
        PluginConfig::Stored(StoredConfig {
            storage_identity: identity.clone(),
            layout,
            settings,
            provider_account: self.provider_account.clone(),
        })
    }
}

impl TryFrom<AccountRow> for Account {
    type Error = RegistryError;

    fn try_from(row: AccountRow) -> Result<Self, RegistryError> {
        let lifecycle = Lifecycle::parse(&row.lifecycle)
            .ok_or_else(|| RegistryError::Corrupt(format!("lifecycle {:?}", row.lifecycle)))?;
        let backend = match &row.localdisk_root {
            // The schema gives a root to localdisk accounts and to no others.
            Some(root) => AccountBackend::LocalDisk(LocalDiskConfig {
                root: PathBuf::from(root),
                quota_bytes: from_sql(row.localdisk_quota_bytes, "quota")?,
                max_objects: from_sql(row.localdisk_max_objects, "object limit")?,
                max_object_bytes: from_sql(row.localdisk_max_object_bytes, "object size limit")?,
            }),
            None => AccountBackend::Plugin {
                plugin_id: row.backend.clone(),
                config: row.plugin_config(),
            },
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
    sqlx::query_as::<_, AccountRow>(select_accounts!("WHERE a.id = ?"))
        .bind(id.0)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(RegistryError::AccountNotFound(id))?
        .try_into()
}

/// Checks that `host` exists and has no account with this label.
async fn check_new_account(
    conn: &mut SqliteConnection,
    host: HostId,
    label: &str,
    key: &str,
) -> Result<(), RegistryError> {
    host_by_id(conn, host).await?;
    let taken: Option<i64> =
        sqlx::query_scalar("SELECT id FROM accounts WHERE host_id = ? AND label_key = ?")
            .bind(host.0)
            .bind(key)
            .fetch_optional(&mut *conn)
            .await?;
    match taken {
        Some(_) => Err(RegistryError::AccountExists(host, label.to_owned())),
        None => Ok(()),
    }
}

/// Records the provider account of `id`, or checks it against the one
/// already confirmed.
async fn record_identity(
    conn: &mut SqliteConnection,
    id: AccountId,
    identity: &str,
) -> Result<(), RegistryError> {
    let (plugin, confirmed): (String, Option<String>) = sqlx::query_as(
        "SELECT plugin_id, provider_account FROM account_storage WHERE account_id = ?",
    )
    .bind(id.0)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(RegistryError::AccountNotFound(id))?;
    match confirmed {
        Some(confirmed) if confirmed == identity => return Ok(()),
        Some(_) => return Err(RegistryError::ProviderAccountChanged(id)),
        None => {}
    }
    let other: Option<i64> = sqlx::query_scalar(
        "SELECT account_id FROM account_storage WHERE plugin_id = ? AND provider_account = ?",
    )
    .bind(&plugin)
    .bind(identity)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(other) = other {
        return Err(RegistryError::ProviderAccountInUse {
            other: AccountId(other),
        });
    }
    sqlx::query("UPDATE account_storage SET provider_account = ? WHERE account_id = ?")
        .bind(identity)
        .bind(id.0)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Host and account registry over a [`MetadataStore`].
#[derive(Debug, Clone)]
pub struct Registry {
    writer: SqlitePool,
    reader: SqlitePool,
    state_dir: PathBuf,
    /// Set once the data key is loaded; credentials need it.
    secrets: Option<Arc<SecretVault>>,
}

impl Registry {
    pub fn new(store: &MetadataStore) -> Self {
        Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
            state_dir: store.state_dir().to_path_buf(),
            secrets: None,
        }
    }

    /// This registry with access to the stored credentials.
    pub fn with_secrets(mut self, vault: Arc<SecretVault>) -> Self {
        self.secrets = Some(vault);
        self
    }

    pub fn secrets(&self) -> Option<&Arc<SecretVault>> {
        self.secrets.as_ref()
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
                check_new_account(conn, host, label, &key).await?;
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

    /// Adds an account of any plugin from the values the owner entered,
    /// checked by the plugin's `validate` (no network). Localdisk accounts
    /// go through [`Self::add_localdisk_account`], which also protects
    /// their roots; every other plugin through [`Self::add_plugin_account`].
    pub async fn add_account(
        &self,
        host: HostId,
        label: &str,
        plugin: &dyn BackendPlugin,
        config: &AccountConfig,
    ) -> Result<Account, RegistryError> {
        if plugin.info().id != LOCALDISK.info().id {
            return self.add_plugin_account(host, label, plugin, config).await;
        }
        label_key(label)?;
        let valid = plugin
            .validate(config)
            .map_err(RegistryError::InvalidConfiguration)?;
        let setting = |key: &'static str| {
            valid.settings.get_u64(key).map_err(|e| {
                RegistryError::InvalidConfiguration(vec![FieldError::new(key, e.to_string())])
            })
        };
        let mut disk = LocalDiskConfig::new(&valid.storage_identity);
        disk.quota_bytes = setting("quota_bytes")?;
        disk.max_objects = setting("max_objects")?;
        disk.max_object_bytes = setting("max_object_bytes")?;
        self.add_localdisk_account(host, label, disk).await
    }

    /// Adds an account of a plugin outside the core, with the plugin's
    /// current layout. [`BackendSet::activate`](crate::storage::pool::BackendSet::activate) opens it.
    /// Localdisk accounts have [`Self::add_localdisk_account`], which also
    /// protects their roots.
    pub async fn add_plugin_account(
        &self,
        host: HostId,
        label: &str,
        plugin: &dyn BackendPlugin,
        config: &AccountConfig,
    ) -> Result<Account, RegistryError> {
        let key = label_key(label)?;
        let info = plugin.info();
        crate::plugins::check_plugin_id(info.id, false).map_err(|reason| {
            RegistryError::InvalidPluginId {
                id: info.id.to_owned(),
                reason,
            }
        })?;
        let valid = plugin
            .validate(config)
            .map_err(RegistryError::InvalidConfiguration)?;
        let settings = settings_to_text(&valid.settings)?;
        let secret = match secret_field(info.fields).and_then(|f| config.secret(f.key)) {
            Some(secret) => Some((secret, self.vault()?)),
            None => None,
        };
        let now = now_ms()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                check_new_account(conn, host, label, &key).await?;
                let same: Option<i64> = sqlx::query_scalar(
                    "SELECT account_id FROM account_storage \
                     WHERE plugin_id = ? AND storage_identity = ?",
                )
                .bind(info.id)
                .bind(&valid.storage_identity)
                .fetch_optional(&mut *conn)
                .await?;
                if let Some(other) = same {
                    return Err(RegistryError::StorageInUse {
                        other: AccountId(other),
                    });
                }
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO accounts (host_id, label, label_key, backend, created_at_ms) \
                     VALUES (?, ?, ?, ?, ?) RETURNING id",
                )
                .bind(host.0)
                .bind(label)
                .bind(&key)
                .bind(info.id)
                .bind(now)
                .fetch_one(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO account_storage (account_id, plugin_id, storage_identity, \
                     layout) VALUES (?, ?, ?, ?)",
                )
                .bind(id)
                .bind(info.id)
                .bind(&valid.storage_identity)
                .bind(i64::from(info.layout))
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO account_settings (account_id, settings, updated_at_ms) \
                     VALUES (?, ?, ?)",
                )
                .bind(id)
                .bind(&settings)
                .bind(now)
                .execute(&mut *conn)
                .await?;
                if let Some((secret, vault)) = secret {
                    vault.store(conn, AccountId(id), secret, None).await?;
                }
                account_by_id(conn, AccountId(id)).await
            },
        )
        .await
    }

    /// Replaces the settings of account `id`. Its host, plugin, and storage
    /// never change.
    pub async fn update_settings(
        &self,
        id: AccountId,
        settings: &Settings,
    ) -> Result<(), RegistryError> {
        let now = now_ms()?;
        let text = settings_to_text(settings)?;
        let limit = |key: &'static str| {
            let value = settings.get_u64(key).map_err(|e| {
                RegistryError::InvalidConfiguration(vec![FieldError::new(key, e.to_string())])
            })?;
            to_sql(value)
        };
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let account = account_by_id(conn, id).await?;
                let changed = match account.backend {
                    AccountBackend::LocalDisk(_) => {
                        sqlx::query(
                            "UPDATE accounts SET localdisk_quota_bytes = ?, \
                             localdisk_max_objects = ?, localdisk_max_object_bytes = ? \
                             WHERE id = ?",
                        )
                        .bind(limit("quota_bytes")?)
                        .bind(limit("max_objects")?)
                        .bind(limit("max_object_bytes")?)
                        .bind(id.0)
                        .execute(&mut *conn)
                        .await?
                    }
                    AccountBackend::Plugin { .. } => {
                        sqlx::query(
                            "UPDATE account_settings SET settings = ?, updated_at_ms = ? \
                             WHERE account_id = ?",
                        )
                        .bind(&text)
                        .bind(now)
                        .bind(id.0)
                        .execute(&mut *conn)
                        .await?
                    }
                };
                match changed.rows_affected() {
                    1 => Ok(()),
                    _ => Err(RegistryError::Corrupt(format!(
                        "account {} has no settings row",
                        id.0
                    ))),
                }
            },
        )
        .await
    }

    /// Asks `backend`, the opened backend of account `id`, for its provider
    /// account and records it, once and for good (ADR 0012 section 10,
    /// decision D6). This is provider traffic, so it runs only on the
    /// owner's request. Until it succeeds, an account whose plugin needs it
    /// gets no data. Two accounts of a plugin never share a provider
    /// account: they would share its quota and its outages.
    pub async fn confirm_provider_account(
        &self,
        id: AccountId,
        backend: &dyn Backend,
    ) -> Result<String, RegistryError> {
        let identity = backend
            .provider_account()
            .await?
            .filter(|identity| !identity.is_empty())
            .ok_or(RegistryError::NoProviderAccount(id))?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| record_identity(conn, id, &identity).await,
        )
        .await?;
        Ok(identity)
    }

    fn vault(&self) -> Result<&Arc<SecretVault>, RegistryError> {
        self.secrets.as_ref().ok_or(RegistryError::NoDataKey)
    }

    /// Stores the credential the owner logged in with, over any other. With
    /// `identity`, the provider account it reaches, only if that is the
    /// confirmed one, or none is confirmed yet and it is no other account's;
    /// it is then confirmed too.
    pub(crate) async fn replace_credential(
        &self,
        id: AccountId,
        secret: &Secret,
        identity: Option<&str>,
    ) -> Result<(), RegistryError> {
        let vault = self.vault()?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                if let Some(identity) = identity {
                    record_identity(conn, id, identity).await?;
                }
                vault.store(conn, id, secret, None).await?;
                let subject: String = sqlx::query_scalar(
                    "SELECT h.label || ' / ' || a.label FROM accounts a \
                     JOIN hosts h ON h.id = a.host_id WHERE a.id = ?",
                )
                .bind(id.0)
                .fetch_one(&mut *conn)
                .await?;
                audit::record(conn, "account credential replaced", &subject).await?;
                Ok::<_, RegistryError>(())
            },
        )
        .await?;
        vault.mark_durable(id);
        Ok(())
    }

    /// Accounts of one host in creation order.
    pub async fn accounts(&self, host: HostId) -> Result<Vec<Account>, RegistryError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                host_by_id(conn, host).await?;
                let rows = sqlx::query_as::<_, AccountRow>(select_accounts!(
                    "WHERE a.host_id = ? ORDER BY a.id"
                ))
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
        let AccountBackend::LocalDisk(config) = &account.backend else {
            return Err(RegistryError::NotLocalDisk(account.id));
        };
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
    fn settings_text_is_canonical() {
        let settings = Settings::new()
            .with("b", "1 & 2 = \u{e4}\n")
            .with("a", "")
            .with("c d", "+");
        let text = settings_to_text(&settings).unwrap_or_default();
        assert_eq!(text, "a=&b=1+%26+2+%3D+%C3%A4%0A&c+d=%2B");
        assert_eq!(settings_from_text(&text), Some(settings));
        assert_eq!(settings_from_text(""), Some(Settings::new()));
        for bad in ["b=1&a=2", "a=1&a=2", "a", "a=%20", "a=1&", "{}"] {
            assert_eq!(settings_from_text(bad), None, "{bad:?}");
        }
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
