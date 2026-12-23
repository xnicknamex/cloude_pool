//! The content write/read path (M1b-4, ADR 0007).
//!
//! **Write:** [`Pool::write`] stages a version and, in the same transaction,
//! records its format parameters, reserves capacity, and records one
//! `planned` row per shard object per host (the durable upload intent). It
//! then encrypts and encodes one stripe at a time on a blocking worker into
//! bounded local staging (ciphertext only), uploads each stripe's shard
//! objects to every placed host, and records each outcome. The version stays
//! invisible: [`Pool::commit`] publishes it only if one host holds every
//! shard of every stripe (default acknowledgement, ADR 0001), atomically with
//! the namespace change and capacity settlement. A failed or replaced
//! write never touches the previous version.
//!
//! **Cancellation is not rollback.** Dropping a write leaves a staged version
//! and rows that name every object it may have created. [`Pool::abandon`],
//! [`Pool::abandon_dropped`] for a writer whose [`StagedGuard`] was dropped,
//! or the recovery in [`Pool::open`] deletes exactly those objects.
//!
//! **Read:** [`Pool::read`] serves any committed version (current or
//! retained) by plaintext range. Each stripe needs any k distinct stored
//! indexes, from any hosts (every host stores identical objects). Only the
//! rows a window needs are fetched, with ranged gets into memory; they are
//! decoded in bounded chunks, and only authenticated plaintext reaches the
//! sink. A shard that fails its checks is set aside and another index or
//! copy is tried; only then are whole objects downloaded to staging.

mod copy;
mod dropped;
mod mirror;
mod pins;
mod read;
mod reclaim;
mod relocate;
mod retire;
mod rows;
mod scrub;
mod write;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use futures_util::StreamExt;
use futures_util::stream;
use sqlx::{SqliteConnection, SqlitePool};

use crate::clock::{SystemWallClock, WallClock};
use crate::hosts::{
    Account, AccountId, Backend, BackendError, Health, HostId, Lifecycle, PluginConfig, Registry,
    RegistryError,
};
use crate::metadata::{
    BEGIN_READ, BEGIN_WRITE, FenceRejected, MetadataStore, TransactionError, WriteFence,
    in_transaction,
};
use crate::namespace::{
    self, Actor, CommitPrecondition, FileVersionId, NamespaceError, NamespacePath, Node,
    VersionState,
};
use crate::plugins::{
    CredentialStore, OpenError, OpenRequest, PluginSet, Secret, Settings, secret_field,
};
use crate::secrets::TrialCredential;
use crate::storage::format::{DataKey, FormatError, KeyId, PoolId};
use crate::storage::placement::{
    Blocked, HostPlan, HostRoom, PlacementError, PlacementPolicy, host_room,
};

pub use copy::{CopyDepth, CopyOutcome, MAX_COPY_NODES};
pub use dropped::StagedGuard;
pub use mirror::{MirrorClaim, MirrorOutcome};
pub use reclaim::{GRACE_DAYS, ReclaimReport};
pub use relocate::{DrainRoom, LEAVING_NAMED, LossImpact};
pub(crate) use retire::min_complete_mirrors;
pub use scrub::{SCRUB_DAYS, ScrubReport};
pub use write::StagedWrite;

/// Most transfers one operation runs at once.
pub const MAX_PARALLEL_TRANSFERS: usize = 64;
/// Upper bound of [`PoolOptions::read_window_frames`] (16 MiB of plaintext).
pub const MAX_READ_WINDOW_FRAMES: u32 = 256;
/// Upper bound of [`PoolOptions::read_ahead`].
pub const MAX_READ_AHEAD: usize = 16;

/// The data key this process holds, normally loaded from the key file by
/// [`Keyring::load`](crate::keys::Keyring::load).
#[derive(Clone)]
pub struct PoolKeys {
    key_id: KeyId,
    data_key: DataKey,
}

impl PoolKeys {
    pub fn new(key_id: KeyId, data_key: DataKey) -> Self {
        Self { key_id, data_key }
    }

    pub fn key_id(&self) -> KeyId {
        self.key_id
    }

    pub(crate) fn data_key(&self) -> &DataKey {
        &self.data_key
    }
}

impl std::fmt::Debug for PoolKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolKeys")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

/// Why an account has no opened backend for this run (ADR 0012 section 14).
/// It says nothing about the account's data, which is never treated as
/// missing or lost because of it.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AccountUnavailable {
    #[error("plugin {0:?} is not in this build")]
    PluginMissing(String),
    #[error("plugin {0:?} is disabled")]
    PluginDisabled(String),
    #[error("its stored configuration is missing")]
    ConfigurationMissing,
    #[error("its storage layout {0} is not supported by this plugin version")]
    LayoutUnsupported(u32),
    #[error("it could not be opened: {0}")]
    OpenFailed(String),
    #[error("it was declared lost")]
    DeclaredLost,
}

/// Longest a plugin may take to open one account.
const OPEN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Account `id`, unless it was removed or declared lost: those are not
/// opened.
async fn usable_account(registry: &Registry, id: AccountId) -> Result<Account, RegistryError> {
    let account = registry.account(id).await?;
    match account.lifecycle {
        Lifecycle::Removed | Lifecycle::DeclaredLost => Err(RegistryError::InvalidTransition {
            id,
            from: account.lifecycle,
        }),
        _ => Ok(account),
    }
}

/// Opens one account, with `settings` and `credentials` instead of its stored
/// ones if given.
/// The outer error is a metadata problem, the inner one the reason this
/// account is unavailable.
async fn open_account(
    registry: &Registry,
    account: &Account,
    plugins: &PluginSet,
    settings: Option<&Settings>,
    credentials: Option<Arc<dyn CredentialStore>>,
) -> Result<Result<Arc<dyn Backend>, AccountUnavailable>, RegistryError> {
    let id = account.backend.plugin_id();
    let Some(plugin) = plugins.get(id) else {
        return Ok(Err(AccountUnavailable::PluginMissing(id.to_owned())));
    };
    if !plugins.is_enabled(id) {
        return Ok(Err(AccountUnavailable::PluginDisabled(id.to_owned())));
    }
    let config = match account.backend.config()? {
        PluginConfig::Stored(config) => config,
        PluginConfig::Missing => return Ok(Err(AccountUnavailable::ConfigurationMissing)),
        PluginConfig::Invalid(reason) => {
            return Ok(Err(AccountUnavailable::OpenFailed(format!(
                "stored configuration is invalid: {reason}"
            ))));
        }
    };
    let credentials = secret_field(plugin.info().fields).and_then(|_| {
        credentials.or_else(|| registry.secrets().map(|vault| vault.handle(account.id)))
    });
    let request = OpenRequest::new(
        &config.storage_identity,
        config.layout,
        settings.unwrap_or(&config.settings),
    )
    .with_provider_account(config.provider_account.as_deref())
    .with_credentials(credentials.as_ref());
    let opened = match tokio::time::timeout(OPEN_DEADLINE, plugin.open(request)).await {
        Ok(opened) => opened,
        Err(_) => {
            return Ok(Err(AccountUnavailable::OpenFailed(
                "it did not open in time".into(),
            )));
        }
    };
    Ok(opened.map_err(|e| match e {
        OpenError::LayoutUnsupported(layout) => AccountUnavailable::LayoutUnsupported(layout),
        other => AccountUnavailable::OpenFailed(other.to_string()),
    }))
}

/// Why an account's settings or credential were not changed.
#[derive(Debug, thiserror::Error)]
pub enum ReconfigureError {
    /// The account does not open with them; the old ones stay in use.
    #[error("the account does not open this way: {0}")]
    Refused(AccountUnavailable),
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

#[derive(Default)]
struct Slots {
    backends: HashMap<AccountId, Arc<dyn Backend>>,
    unavailable: BTreeMap<AccountId, AccountUnavailable>,
    /// Accounts whose plugin needs a confirmed provider account.
    needs_provider_account: HashSet<AccountId>,
    health: Option<Arc<Health>>,
}

/// The opened backend of each account the pool may use, shared by the pool,
/// the backups, and the admin pages: clones are handles to one registry. An
/// account without a backend is unavailable: never planned, never read, its
/// objects neither deleted nor counted as absent.
///
/// Accounts can be opened, replaced, and closed while the daemon runs
/// ([`Self::activate`], [`Self::reconfigure`]). An operation keeps the
/// backend [`Self::get`] gave it to its end; a change only concerns later
/// ones. The lock guards plain maps and is never held across an await.
#[derive(Clone, Default)]
pub struct BackendSet {
    slots: Arc<RwLock<Slots>>,
    /// Held while one account is opened and installed, so that two changes
    /// cannot install an older backend over a newer one.
    changing: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for BackendSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let slots = self.read();
        let mut ids: Vec<_> = slots.backends.keys().copied().collect();
        ids.sort();
        f.debug_struct("BackendSet")
            .field("accounts", &ids)
            .field("unavailable", &slots.unavailable)
            .finish()
    }
}

impl BackendSet {
    pub fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> RwLockReadGuard<'_, Slots> {
        // A panic elsewhere cannot leave these plain maps inconsistent.
        self.slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Slots> {
        self.slots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn insert(&mut self, account: AccountId, backend: Arc<dyn Backend>) {
        let mut slots = self.write();
        slots.unavailable.remove(&account);
        slots.backends.insert(account, backend);
    }

    /// The backend `account` has now.
    pub fn get(&self, account: AccountId) -> Option<Arc<dyn Backend>> {
        self.read().backends.get(&account).cloned()
    }

    /// Observes the health of every account opened now or later: each
    /// operation gets a deadline, and an account that is out is not asked
    /// again before its next probe (ADR 0014 section 2).
    pub async fn monitor(
        &mut self,
        registry: &Registry,
        health: Arc<Health>,
    ) -> Result<(), RegistryError> {
        let opened: Vec<_> = self
            .read()
            .backends
            .iter()
            .map(|(&id, backend)| (id, Arc::clone(backend)))
            .collect();
        for (id, backend) in opened {
            let host = registry.account(id).await?.host_id;
            let guarded = health.guard(id, host, backend);
            self.write().backends.insert(id, guarded);
        }
        self.write().health = Some(health);
        Ok(())
    }

    pub fn health(&self) -> Option<Arc<Health>> {
        self.read().health.clone()
    }

    /// Whether objects on `account` can be read now, as far as is known.
    pub fn readable(&self, account: AccountId) -> bool {
        let slots = self.read();
        slots.backends.contains_key(&account)
            && slots.health.as_ref().is_none_or(|h| h.readable(account))
    }

    /// Whether `account` can take new objects now, as far as is known.
    pub fn writable(&self, account: AccountId) -> bool {
        let slots = self.read();
        slots.backends.contains_key(&account)
            && slots.health.as_ref().is_none_or(|h| h.writable(account))
    }

    /// Whether `account` is opened but known to be out for now.
    pub(crate) fn is_out(&self, account: AccountId) -> bool {
        self.get(account).is_some() && !self.readable(account)
    }

    /// Records why an account has no backend.
    pub fn insert_unavailable(&mut self, account: AccountId, reason: AccountUnavailable) {
        self.close(account, reason);
    }

    fn close(&self, account: AccountId, reason: AccountUnavailable) {
        let mut slots = self.write();
        slots.backends.remove(&account);
        slots.unavailable.insert(account, reason);
        if let Some(health) = &slots.health {
            health.forget(account);
        }
    }

    /// Stops using an account declared lost. Waits for a change of it that
    /// is under way, which may have begun before the declaration.
    pub(crate) async fn close_lost(&self, account: AccountId) {
        let _changing = self.changing.lock().await;
        self.close(account, AccountUnavailable::DeclaredLost);
    }

    /// The accounts that could not be opened, in id order.
    pub fn unavailable(&self) -> BTreeMap<AccountId, AccountUnavailable> {
        self.read().unavailable.clone()
    }

    /// The accounts that get no new data until their provider account is
    /// confirmed (decision D6). They are opened, read, and cleaned. Read
    /// from the database each time, so a confirmation counts at once.
    pub(crate) async fn unconfirmed(
        &self,
        conn: &mut SqliteConnection,
    ) -> Result<BTreeSet<AccountId>, sqlx::Error> {
        if self.read().needs_provider_account.is_empty() {
            return Ok(BTreeSet::new());
        }
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT account_id FROM account_storage WHERE provider_account IS NULL",
        )
        .fetch_all(conn)
        .await?;
        let slots = self.read();
        Ok(ids
            .into_iter()
            .map(AccountId::new)
            .filter(|id| slots.needs_provider_account.contains(id))
            .collect())
    }

    /// Opens every account of every host that is not removed, one by one,
    /// through the plugin its stored id names. An account that cannot be
    /// opened is recorded with its reason and changes nothing stored; only a
    /// metadata error fails the set.
    pub async fn open(registry: &Registry, plugins: &PluginSet) -> Result<Self, RegistryError> {
        let set = Self::new();
        for host in registry.hosts().await? {
            for account in registry.accounts(host.id).await? {
                if account.lifecycle == Lifecycle::DeclaredLost {
                    set.close(account.id, AccountUnavailable::DeclaredLost);
                } else if account.lifecycle != Lifecycle::Removed {
                    let opened = open_account(registry, &account, plugins, None, None).await?;
                    set.install(&account, plugins, opened);
                }
            }
        }
        Ok(set)
    }

    /// Makes `opened` what operations on `account` use from now on.
    fn install(
        &self,
        account: &Account,
        plugins: &PluginSet,
        opened: Result<Arc<dyn Backend>, AccountUnavailable>,
    ) {
        let backend = match opened {
            Ok(backend) => backend,
            Err(reason) => return self.close(account.id, reason),
        };
        let mut slots = self.write();
        let backend = match &slots.health {
            Some(health) => health.guard(account.id, account.host_id, backend),
            None => backend,
        };
        // Before the backend: a write must not see it as confirmed.
        let plugin = plugins.get(account.backend.plugin_id());
        if plugin.is_some_and(|p| p.info().provider_account) {
            slots.needs_provider_account.insert(account.id);
        }
        slots.unavailable.remove(&account.id);
        slots.backends.insert(account.id, backend);
    }

    /// Opens account `id` with its stored configuration while the daemon
    /// runs: a new account, or one that did not open before. An account
    /// already opened stays as it is.
    pub async fn activate(
        &self,
        registry: &Registry,
        plugins: &PluginSet,
        id: AccountId,
    ) -> Result<Result<(), AccountUnavailable>, RegistryError> {
        let _changing = self.changing.lock().await;
        if self.get(id).is_some() {
            return Ok(Ok(()));
        }
        let account = usable_account(registry, id).await?;
        let opened = open_account(registry, &account, plugins, None, None).await?;
        let result = opened.as_ref().map(|_| ()).map_err(Clone::clone);
        self.install(&account, plugins, opened);
        Ok(result)
    }

    /// Changes the settings of account `id`: opens it with them first, and
    /// only if that works stores them and uses the new backend.
    pub async fn reconfigure(
        &self,
        registry: &Registry,
        plugins: &PluginSet,
        id: AccountId,
        settings: &Settings,
    ) -> Result<(), ReconfigureError> {
        let _changing = self.changing.lock().await;
        let account = usable_account(registry, id).await?;
        let opened = open_account(registry, &account, plugins, Some(settings), None)
            .await?
            .map_err(ReconfigureError::Refused)?;
        registry.update_settings(id, settings).await?;
        self.install(&account, plugins, Ok(opened));
        Ok(())
    }

    /// Logs account `id` in with a new credential (ADR 0014 section 4). The
    /// credential is tried first, held in memory only: if it does not work,
    /// or reaches another provider account than the confirmed one, nothing
    /// is stored and the account stays as it is. This is provider traffic
    /// at the owner's request.
    pub async fn reauthenticate(
        &self,
        registry: &Registry,
        plugins: &PluginSet,
        id: AccountId,
        secret: Secret,
    ) -> Result<(), ReconfigureError> {
        let _changing = self.changing.lock().await;
        let account = usable_account(registry, id).await?;
        let trial = Arc::new(TrialCredential::new(secret));
        let handle = Arc::clone(&trial) as Arc<dyn CredentialStore>;
        let backend = open_account(registry, &account, plugins, None, Some(handle))
            .await?
            .map_err(ReconfigureError::Refused)?;
        let needs_identity = plugins
            .get(account.backend.plugin_id())
            .is_some_and(|p| p.info().provider_account);
        let asked = tokio::time::timeout(OPEN_DEADLINE, async {
            if needs_identity {
                backend.provider_account().await
            } else {
                backend.check().await.map(|()| None)
            }
        });
        let identity = match asked.await {
            Ok(answer) => answer.map_err(RegistryError::Backend)?,
            Err(_) => return Err(RegistryError::Backend(BackendError::TimedOut).into()),
        }
        .filter(|identity| !identity.is_empty());
        if needs_identity && identity.is_none() {
            return Err(RegistryError::NoProviderAccount(id).into());
        }
        drop(backend);
        registry
            .replace_credential(id, &trial.get().secret, identity.as_deref())
            .await?;
        let account = registry.account(id).await?;
        let opened = open_account(registry, &account, plugins, None, None).await?;
        let result = opened.as_ref().map(|_| ()).map_err(Clone::clone);
        self.install(&account, plugins, opened);
        result.map_err(ReconfigureError::Refused)
    }

    /// Tries again to open the accounts that failed to open, for example
    /// because their folder was not mounted. Returns those that did.
    /// A missing or disabled plugin is not retried: it needs a restart.
    pub async fn reopen_failed(
        &self,
        registry: &Registry,
        plugins: &PluginSet,
    ) -> Result<Vec<AccountId>, RegistryError> {
        let mut opened = Vec::new();
        for (id, reason) in self.unavailable() {
            if matches!(reason, AccountUnavailable::OpenFailed(_))
                && self.activate(registry, plugins, id).await?.is_ok()
            {
                opened.push(id);
            }
        }
        Ok(opened)
    }

    /// [`Self::open`] with the built-in plugins only.
    pub async fn open_localdisk(registry: &Registry) -> Result<Self, RegistryError> {
        Self::open(registry, &PluginSet::builtin()).await
    }
}

/// Tunables of a [`Pool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolOptions {
    /// Uploads, downloads, or deletes one operation runs at once
    /// (1 to [`MAX_PARALLEL_TRANSFERS`]).
    pub parallel_transfers: usize,
    /// Frames per stripe for new versions; `None` uses the profile default.
    /// Smaller stripes bound staging more tightly at some overhead.
    pub frames_per_stripe: Option<u32>,
    pub placement: PlacementPolicy,
    /// Frames (64 KiB of plaintext each) one read fetches and decodes at
    /// once (1 to [`MAX_READ_WINDOW_FRAMES`]).
    pub read_window_frames: u32,
    /// Decoded windows a read may hold ahead of its sink (1 to
    /// [`MAX_READ_AHEAD`]), so downloads overlap sending.
    pub read_ahead: usize,
}

impl Default for PoolOptions {
    fn default() -> Self {
        Self {
            parallel_transfers: 8,
            frames_per_stripe: None,
            placement: PlacementPolicy::default(),
            read_window_frames: 16,
            read_ahead: 2,
        }
    }
}

/// State of one shard row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShardState {
    /// Recorded before upload; the object may or may not exist.
    Planned,
    /// Published with the expected length and MAC.
    Stored,
    /// Known not to exist.
    Absent,
}

impl ShardState {
    fn as_sql(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Stored => "stored",
            Self::Absent => "absent",
        }
    }
}

/// Shard counts of one host for one version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostCopy {
    pub host: HostId,
    /// k+m times the stripe count.
    pub expected: u64,
    pub stored: u64,
    /// Planned shards whose upload outcome is not known, and stored ones
    /// being retired or found damaged.
    pub unknown: u64,
    pub absent: u64,
}

impl HostCopy {
    /// Every shard of every stripe is stored on this host.
    pub fn is_complete(&self) -> bool {
        self.stored == self.expected
    }
}

/// Where a version's shards are, for the admin detail view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub data_shards: u8,
    pub total_shards: u8,
    pub stripes: u64,
    /// One entry per account holding rows of the version, by host then
    /// account.
    pub accounts: Vec<AccountShards>,
    /// The fewest distinct shard indexes any stripe has stored on accounts
    /// available in this run, over all hosts: the stripe is readable from
    /// `data_shards` of them, so this minus `data_shards` more losses are
    /// survived.
    pub min_available_indexes: u8,
}

/// One account's shards of a version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountShards {
    pub host: HostId,
    pub account: AccountId,
    pub stored: u64,
    /// Planned shards whose upload outcome is not known.
    pub unknown: u64,
    pub absent: u64,
    pub stored_bytes: u64,
    /// Stored shards the last check found missing or invalid; they are not
    /// in `stored`.
    pub damaged: u64,
    /// Stored shards never verified since their upload, and the oldest
    /// verification of the others.
    pub unverified: u64,
    pub verified_at_ms: Option<i64>,
    /// Bit `i` set: index `i` is stored on this account in some stripe.
    pub indexes: u8,
    /// Whether the account is opened in this run and not known to be out.
    pub available: bool,
}

/// One shard that did not reach `stored` during a write.
#[derive(Debug)]
pub struct ShardFailure {
    pub host: HostId,
    pub stripe: u64,
    pub index: u8,
    pub account: AccountId,
    /// `Planned` when the outcome is unknown, `Absent` when it surely failed.
    pub state: ShardState,
    pub error: Option<BackendError>,
}

/// Result of deleting a version's objects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// Objects deleted or confirmed missing.
    pub removed: u64,
    /// Objects that may still exist (account unavailable or delete failed).
    pub remaining: u64,
}

impl std::ops::AddAssign for CleanupReport {
    fn add_assign(&mut self, other: Self) {
        self.removed += other.removed;
        self.remaining += other.remaining;
    }
}

/// What [`Pool::open`] found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Writes interrupted by the previous shutdown, now abandoned.
    pub abandoned: Vec<FileVersionId>,
    pub cleanup: CleanupReport,
}

#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error(transparent)]
    Namespace(#[from] NamespaceError),
    #[error(transparent)]
    Placement(#[from] PlacementError),
    #[error(transparent)]
    Format(#[from] FormatError),
    #[error("no requested host can hold this version")]
    NoHostPlaced { plans: Vec<HostPlan> },
    /// Like [`Self::NoHostPlaced`], but accounts that are only out for now
    /// would be enough.
    #[error("no requested host can be used now: too many of its accounts are out")]
    HostsOut { plans: Vec<HostPlan> },
    #[error("no host holds every shard of version {version:?}")]
    NoCompleteHost {
        version: FileVersionId,
        hosts: Vec<HostCopy>,
        blocked: Vec<(HostId, Blocked)>,
        failures: Vec<ShardFailure>,
    },
    #[error("write of version {version:?} aborted: {cause}")]
    WriteAborted {
        version: FileVersionId,
        cause: Box<PoolError>,
        /// `None` if cleanup itself failed; recovery retries it.
        cleanup: Option<CleanupReport>,
    },
    #[error("body ended after {got} of {expected} bytes")]
    BodyTooShort { expected: u64, got: u64 },
    #[error("body is longer than the declared {expected} bytes")]
    BodyTooLong { expected: u64 },
    #[error("reading the body: {0}")]
    Body(#[source] io::Error),
    #[error("version {version:?} is {state:?}; only committed versions are readable")]
    NotReadable {
        version: FileVersionId,
        state: VersionState,
    },
    #[error("range {start}..{end} is not within the version's {len} bytes")]
    RangeNotSatisfiable { start: u64, end: u64, len: u64 },
    #[error("version {0:?} has no stored content")]
    NoContent(FileVersionId),
    #[error("data key {0} is not loaded")]
    KeyUnavailable(u32),
    #[error("stripe {stripe}: need {needed} distinct verified shard indexes, found {found}")]
    NotEnoughShards {
        stripe: u64,
        needed: u8,
        found: usize,
    },
    #[error("writing to the sink: {0}")]
    Sink(#[source] io::Error),
    #[error("local staging: {0}")]
    Staging(#[source] io::Error),
    #[error("random number generator: {0}")]
    Random(String),
    #[error("commit refused: {0}")]
    Fenced(#[from] FenceRejected),
    #[error("a pool is already open on this metadata store")]
    AlreadyOpen,
    #[error("invalid pool option: {0}")]
    InvalidOption(&'static str),
    #[error("system clock is before the Unix epoch or out of range")]
    Clock,
    #[error("blocking worker failed: {0}")]
    Worker(String),
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("corrupt metadata: {0}")]
    Corrupt(String),
    #[error("{original}; rollback also failed: {rollback}")]
    RollbackFailed {
        original: Box<PoolError>,
        rollback: sqlx::Error,
    },
}

impl TransactionError for PoolError {
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self {
        Self::RollbackFailed {
            original: Box::new(original),
            rollback,
        }
    }
}

fn now_ms() -> Result<i64, PoolError> {
    crate::clock::unix_now_ms().ok_or(PoolError::Clock)
}

/// The content service over one metadata store.
pub struct Pool {
    writer: SqlitePool,
    reader: SqlitePool,
    namespace: namespace::Namespace,
    pool_id: PoolId,
    keys: PoolKeys,
    backends: BackendSet,
    staging: PathBuf,
    options: PoolOptions,
    next_staging: AtomicU64,
    dropped: Arc<dropped::Dropped>,
    pins: Arc<pins::Pins>,
    scrub: std::sync::Mutex<scrub::ScrubState>,
    reclaim: std::sync::Mutex<reclaim::ReclaimState>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("keys", &self.keys)
            .field("backends", &self.backends)
            .field("staging", &self.staging)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl Pool {
    /// What `host` could take now, for a preview.
    pub(crate) async fn host_room(
        &self,
        conn: &mut SqliteConnection,
        host: HostId,
    ) -> Result<HostRoom, PoolError> {
        let unavailable = self.unavailable_on(conn, host).await?;
        Ok(host_room(conn, host, &unavailable, self.options.placement).await?)
    }

    /// The accounts opened for this run, and why the others are not.
    pub fn backends(&self) -> &BackendSet {
        &self.backends
    }

    /// Opens the content service, at most once per store, and recovers from
    /// the previous run: clears staging, abandons every version still staged
    /// (no write survives a restart), and deletes the objects of abandoned
    /// versions that may still exist.
    pub async fn open(
        store: &MetadataStore,
        keys: PoolKeys,
        backends: BackendSet,
        options: PoolOptions,
    ) -> Result<(Self, RecoveryReport), PoolError> {
        Self::open_with_clock(store, keys, backends, options, Arc::new(SystemWallClock)).await
    }

    /// [`Pool::open`] with `clock` for commit timestamps and lock expiry.
    pub async fn open_with_clock(
        store: &MetadataStore,
        keys: PoolKeys,
        backends: BackendSet,
        options: PoolOptions,
        clock: Arc<dyn WallClock>,
    ) -> Result<(Self, RecoveryReport), PoolError> {
        if !(1..=MAX_PARALLEL_TRANSFERS).contains(&options.parallel_transfers) {
            return Err(PoolError::InvalidOption(
                "parallel transfers must be 1 to 64",
            ));
        }
        if !(1..=MAX_READ_WINDOW_FRAMES).contains(&options.read_window_frames) {
            return Err(PoolError::InvalidOption(
                "read window frames must be 1 to 256",
            ));
        }
        if !(1..=MAX_READ_AHEAD).contains(&options.read_ahead) {
            return Err(PoolError::InvalidOption("read-ahead must be 1 to 16"));
        }
        if !store.claim_pool() {
            return Err(PoolError::AlreadyOpen);
        }
        let writer = store.writer().clone();
        let pool_id = in_transaction(
            store.reader(),
            BEGIN_READ,
            async |conn: &mut SqliteConnection| rows::pool_id(conn).await,
        )
        .await?;
        let staging = store.state_dir().join("staging");
        match tokio::fs::remove_dir_all(&staging).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(PoolError::Staging(e)),
        }
        crate::state::create_private_dir(&staging)
            .await
            .map_err(PoolError::Staging)?;
        let pool = Self {
            writer,
            reader: store.reader().clone(),
            namespace: namespace::Namespace::with_clock(store, clock),
            pool_id,
            keys,
            backends,
            staging,
            options,
            next_staging: AtomicU64::new(0),
            dropped: Arc::default(),
            pins: Arc::default(),
            scrub: std::sync::Mutex::default(),
            reclaim: std::sync::Mutex::default(),
        };
        let report = pool.recover().await?;
        Ok((pool, report))
    }

    async fn recover(&self) -> Result<RecoveryReport, PoolError> {
        let staged = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| rows::staged_versions(conn).await,
        )
        .await?;
        for &version in &staged {
            in_transaction(
                &self.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| {
                    namespace::abandon_version_in(conn, version).await?;
                    rows::settle_abandoned(conn, version).await
                },
            )
            .await?;
        }
        let cleanup = self.cleanup_abandoned().await?;
        Ok(RecoveryReport {
            abandoned: staged,
            cleanup,
        })
    }

    /// Retries deleting the objects of abandoned versions that may still
    /// exist. Safe to call at any time. After a restore they wait for the
    /// owner like everything reclaimed: a write that was running when the
    /// backup was made may have been committed later.
    pub async fn cleanup_abandoned(&self) -> Result<CleanupReport, PoolError> {
        let versions = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| rows::abandoned_with_live_shards(conn).await,
        )
        .await?;
        let mut total = CleanupReport::default();
        if self.reclamation_held().await? {
            total.remaining = in_transaction(
                &self.reader,
                BEGIN_READ,
                async |conn: &mut SqliteConnection| {
                    let mut n = 0;
                    for &version in &versions {
                        n += rows::live_shards(conn, version).await?.len() as u64;
                    }
                    Ok::<_, PoolError>(n)
                },
            )
            .await?;
            return Ok(total);
        }
        for version in versions {
            total += self.delete_objects(version).await?;
        }
        Ok(total)
    }

    /// Publishes a staged version at `path` if one host holds every shard of
    /// every stripe. The namespace change, shard records, and capacity
    /// settlement commit together. On error nothing changes and the version
    /// stays staged; the caller may retry or [`Pool::abandon`] it. Acts as
    /// [`Actor::system`]: locks are honored, none can be satisfied.
    pub async fn commit(
        &self,
        version: FileVersionId,
        path: &NamespacePath,
        precondition: CommitPrecondition,
    ) -> Result<Node, PoolError> {
        self.commit_as(version, path, precondition, &Actor::system())
            .await
    }

    /// [`Pool::commit`], with `fence` checked in the commit transaction
    /// first: a credential revoked before the commit stops it. Holds no
    /// locks.
    pub async fn commit_fenced(
        &self,
        version: FileVersionId,
        path: &NamespacePath,
        precondition: CommitPrecondition,
        fence: &dyn WriteFence,
    ) -> Result<Node, PoolError> {
        self.commit_as(version, path, precondition, &Actor::fenced(fence))
            .await
    }

    /// [`Pool::commit`] for `actor`: its fence is checked first, and the
    /// locks on the file (or on the parent of a new file) must be satisfied,
    /// in the commit transaction.
    pub async fn commit_as(
        &self,
        version: FileVersionId,
        path: &NamespacePath,
        precondition: CommitPrecondition,
        actor: &Actor<'_>,
    ) -> Result<Node, PoolError> {
        let now = self.namespace.now()?;
        let pool_id = self.pool_id;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                check_fence(actor, conn).await?;
                commit_checked_in(conn, pool_id, version, path, precondition, actor, now).await
            },
        )
        .await
    }

    /// Abandons a staged version and deletes every object it may have
    /// created. Objects on unreachable accounts are retried by
    /// [`Pool::cleanup_abandoned`] and at the next open.
    pub async fn abandon(&self, version: FileVersionId) -> Result<CleanupReport, PoolError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                namespace::abandon_version_in(conn, version).await?;
                rows::settle_abandoned(conn, version).await
            },
        )
        .await?;
        self.delete_objects(version).await
    }

    /// Where the shards of `version` are, or `None` for a version without
    /// content (an empty file).
    // shortcut: walks every stored row of the version once (streamed, not
    // held) to find the weakest stripe; a per-stripe counter table would
    // make this constant if large files make detail pages slow.
    pub async fn placement(&self, version: FileVersionId) -> Result<Option<Placement>, PoolError> {
        let pool_id = self.pool_id;
        let available = |account: AccountId| self.backends.readable(account);
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let v = namespace::file_version_in(conn, version).await?;
                let Some(identity) = rows::identity(conn, pool_id, version, v.size_bytes).await?
                else {
                    return Ok(None);
                };
                let mut accounts = rows::account_shards(conn, version).await?;
                for a in &mut accounts {
                    a.available = available(a.account);
                }
                let stripes = identity.stripe_count();
                let min = rows::min_indexes(conn, version, stripes, &available).await?;
                Ok(Some(Placement {
                    data_shards: identity.profile().data_shards(),
                    total_shards: identity.profile().total_shards(),
                    stripes,
                    accounts,
                    min_available_indexes: min,
                }))
            },
        )
        .await
    }

    /// Per-host shard counts of a version (empty for a version without
    /// content).
    pub async fn host_copies(&self, version: FileVersionId) -> Result<Vec<HostCopy>, PoolError> {
        let pool_id = self.pool_id;
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let v = namespace::file_version_in(conn, version).await?;
                match rows::identity(conn, pool_id, version, v.size_bytes).await? {
                    Some(identity) => {
                        let expected =
                            identity.stripe_count() * u64::from(identity.profile().total_shards());
                        rows::host_copies(conn, version, expected).await
                    }
                    None => Ok(Vec::new()),
                }
            },
        )
        .await
    }

    /// Deletes the objects of an abandoned version that may exist, and
    /// records each confirmed removal.
    async fn delete_objects(&self, version: FileVersionId) -> Result<CleanupReport, PoolError> {
        let live = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| rows::live_shards(conn, version).await,
        )
        .await?;
        let outcomes: Vec<(rows::ShardRow, bool)> = stream::iter(live)
            .map(|row| async move {
                let removed = match self.backends.get(row.account) {
                    Some(backend) => matches!(
                        backend.delete(&row.name).await,
                        Ok(()) | Err(BackendError::NotFound)
                    ),
                    None => false,
                };
                (row, removed)
            })
            .buffer_unordered(self.options.parallel_transfers)
            .collect()
            .await;
        let report = CleanupReport {
            removed: outcomes.iter().filter(|(_, r)| *r).count() as u64,
            remaining: outcomes.iter().filter(|(_, r)| !*r).count() as u64,
        };
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                for (row, removed) in &outcomes {
                    if *removed {
                        rows::set_state(
                            conn,
                            version,
                            row.host,
                            row.stripe,
                            row.index,
                            ShardState::Absent,
                            None,
                        )
                        .await?;
                    }
                }
                rows::settle_abandoned(conn, version).await
            },
        )
        .await?;
        Ok(report)
    }

    fn staging_path(&self, kind: &str) -> PathBuf {
        let n = self
            .next_staging
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.staging.join(format!("{kind}-{n}"))
    }
}

/// Runs the actor's fence, reporting a refusal as [`PoolError::Fenced`].
async fn check_fence(actor: &Actor<'_>, conn: &mut SqliteConnection) -> Result<(), PoolError> {
    actor.check_fence(conn).await.map_err(|e| match e {
        NamespaceError::Fenced(rejected) => PoolError::Fenced(rejected),
        other => PoolError::Namespace(other),
    })
}

/// Publishes `version` at `path` inside the caller's write transaction if it
/// has no content or one host holds every shard; the actor's fence is the
/// caller's to check.
async fn commit_checked_in(
    conn: &mut SqliteConnection,
    pool_id: PoolId,
    version: FileVersionId,
    path: &NamespacePath,
    precondition: CommitPrecondition,
    actor: &Actor<'_>,
    now: i64,
) -> Result<Node, PoolError> {
    let staged = namespace::file_version_in(conn, version).await?;
    let identity = rows::identity(conn, pool_id, version, staged.size_bytes).await?;
    if let Some(identity) = &identity {
        let expected = identity.stripe_count() * u64::from(identity.profile().total_shards());
        let hosts = rows::host_copies(conn, version, expected).await?;
        if staged.state == VersionState::Staged && !hosts.iter().any(HostCopy::is_complete) {
            return Err(PoolError::NoCompleteHost {
                version,
                hosts,
                blocked: Vec::new(),
                failures: Vec::new(),
            });
        }
    } else if staged.size_bytes > 0 {
        return Err(PoolError::NoContent(version));
    }
    let node = namespace::commit_version_in(conn, version, path, precondition, actor, now).await?;
    if identity.is_some() {
        rows::settle_commit(conn, version).await?;
    }
    Ok(node)
}

/// Removes staging files, ignoring files that are already gone.
async fn remove_staging(paths: &[PathBuf]) {
    for path in paths {
        // Best effort: leftovers are cleared at the next open.
        let _ = tokio::fs::remove_file(path).await;
    }
}
