//! Accounts of plugins outside the core, and starts where some accounts
//! cannot be opened: each has a reason, the others work, and nothing stored
//! about the unavailable ones changes (ADR 0012 sections 11, 12, and 14).

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cloude_pool::backup::{BackupOptions, Backups, Destination, open_local_backup_dir, restore};
use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::hosts::{
    AccountBackend, AccountId, Condition, FaultyBackend, HostId, LOCALDISK, Limit, LocalDisk,
    LocalDiskConfig, PluginConfig, Registry, RegistryError,
};
use cloude_pool::keys::{Keyring, RecoveryKey};
use cloude_pool::metadata::MetadataStore;
use cloude_pool::mirrors::Mirrors;
use cloude_pool::namespace::{Actor, CommitPrecondition, FileVersionId, MirrorChoice};
use cloude_pool::plugins::{AccountConfig, PluginSet, Settings};
use cloude_pool::state::StateLock;
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{
    AccountUnavailable, BackendSet, CleanupReport, Pool, PoolError, PoolOptions,
};
use common::plugin::{FOLDER, IDENTIFIED};
use common::schema::{rows, run};
use common::{data, metadata_path, open_at, p, raw_pool};

const FOLDER_ID: &str = "test.folder";
const LEN: u64 = 1_500_000;

fn with_folder() -> PluginSet {
    let mut set = PluginSet::builtin();
    set.add(&FOLDER);
    set
}

fn without_folder() -> PluginSet {
    PluginSet::builtin()
}

fn folder_disabled() -> PluginSet {
    let mut set = with_folder();
    set.enable_only(&["localdisk"]).unwrap();
    set
}

/// One state directory and the folders of its accounts.
struct Site {
    state: tempfile::TempDir,
    roots: tempfile::TempDir,
    recovery: RecoveryKey,
}

impl Site {
    async fn new() -> Self {
        let state = tempfile::tempdir().unwrap();
        let (store, _) = open_at(state.path()).await;
        let (_, recovery) = Keyring::new(&store).initialize().await.unwrap();
        store.close().await;
        Self {
            state,
            roots: tempfile::tempdir().unwrap(),
            recovery,
        }
    }

    fn root(&self, name: &str) -> PathBuf {
        self.roots.path().join(name)
    }

    fn config(&self, name: &str) -> AccountConfig {
        std::fs::create_dir_all(self.root(name)).unwrap();
        AccountConfig::new()
            .with("root", self.root(name).to_str().unwrap())
            .with("quota_bytes", "1073741824")
            .with("max_objects", "100000")
            .with("max_object_bytes", "268435456")
    }

    async fn add_folder(&self, store: &MetadataStore, host: HostId, name: &str) -> AccountId {
        Registry::new(store)
            .add_plugin_account(host, name, &FOLDER, &self.config(name))
            .await
            .unwrap()
            .id
    }

    async fn add_disk(&self, store: &MetadataStore, host: HostId, name: &str) -> AccountId {
        std::fs::create_dir_all(self.root(name)).unwrap();
        let mut config = LocalDiskConfig::new(self.root(name));
        config.quota_bytes = Some(1 << 30);
        config.max_objects = Some(100_000);
        config.max_object_bytes = Some(1 << 28);
        Registry::new(store)
            .add_localdisk_account(host, name, config)
            .await
            .unwrap()
            .id
    }

    async fn raw(&self, sql: &str) {
        let raw = raw_pool(&metadata_path(self.state.path())).await;
        run(&raw, sql).await.unwrap();
        raw.close().await;
    }
}

async fn host(store: &MetadataStore, label: &str) -> HostId {
    common::target_host(store, label).await.id
}

async fn open_set(store: &MetadataStore, plugins: &PluginSet) -> BackendSet {
    BackendSet::open(&Registry::new(store), plugins)
        .await
        .unwrap()
}

/// Opens the pool over the accounts `plugins` can open, with their capacity
/// observed first.
async fn open_pool(store: &MetadataStore, plugins: &PluginSet) -> Pool {
    let set = open_set(store, plugins).await;
    let registry = Registry::new(store);
    for host in registry.hosts().await.unwrap() {
        for account in registry.accounts(host.id).await.unwrap() {
            if let Some(backend) = set.get(account.id) {
                CapacityLedger::new(store)
                    .record(
                        account.id,
                        &backend.quota().await.unwrap(),
                        &backend.capabilities(),
                    )
                    .await
                    .unwrap();
            }
        }
    }
    let keys = Keyring::new(store).load().await.unwrap();
    let (pool, _) = Pool::open(store, keys, set, PoolOptions::default())
        .await
        .unwrap();
    pool
}

async fn put(pool: &Pool, path: &str, hosts: &[HostId], bytes: &[u8]) -> FileVersionId {
    let mut body = bytes;
    let version = pool
        .write(hosts, bytes.len() as u64, &mut body)
        .await
        .unwrap()
        .version;
    pool.commit(version, &p(path), CommitPrecondition::Any)
        .await
        .unwrap();
    version
}

async fn read(pool: &Pool, path: &str, len: u64) -> Result<Vec<u8>, PoolError> {
    let mut out = Vec::new();
    pool.read_path(&p(path), 0..len, &mut out).await?;
    Ok(out)
}

// ---------------------------------------------------------------- registry

#[tokio::test]
async fn plugin_accounts_are_stored_completely_or_not_at_all() {
    let site = Site::new().await;
    let (store, _) = open_at(site.state.path()).await;
    let registry = Registry::new(&store);
    let h = host(&store, "h").await;
    let id = site.add_folder(&store, h, "a").await;

    let account = registry.account(id).await.unwrap();
    assert_eq!(
        registry.accounts(h).await.unwrap(),
        std::slice::from_ref(&account)
    );
    assert_eq!(account.backend.plugin_id(), FOLDER_ID);
    let AccountBackend::Plugin {
        config: PluginConfig::Stored(stored),
        ..
    } = account.backend
    else {
        panic!("{account:?}");
    };
    let canonical = site.root("a").canonicalize().unwrap();
    assert_eq!(stored.storage_identity, canonical.to_str().unwrap());
    assert_eq!((stored.layout, stored.provider_account), (1, None));
    assert_eq!(
        stored.settings,
        Settings::new()
            .with("quota_bytes", "1073741824")
            .with("max_objects", "100000")
            .with("max_object_bytes", "268435456")
    );

    let add = async |host, label: &str, config| {
        registry
            .add_plugin_account(host, label, &FOLDER, &config)
            .await
            .unwrap_err()
    };
    let error = add(h, "b", site.config("a")).await;
    assert!(matches!(error, RegistryError::StorageInUse { other } if other == id));
    let error = add(h, "A", site.config("b")).await;
    assert!(matches!(error, RegistryError::AccountExists(..)));
    let error = add(HostId::new(99), "b", site.config("b")).await;
    assert!(matches!(error, RegistryError::HostNotFound(_)));
    let error = add(h, "b", site.config("b").with("color", "red")).await;
    assert!(
        matches!(&error, RegistryError::InvalidConfiguration(e) if e[0].key == "color"),
        "{error}"
    );
    // Localdisk accounts keep their own path, which protects their roots.
    let error = registry
        .add_plugin_account(h, "b", &LOCALDISK, &site.config("b"))
        .await
        .unwrap_err();
    assert!(matches!(error, RegistryError::InvalidPluginId { .. }));
    let account = registry.account(id).await.unwrap();
    assert!(matches!(
        registry.open_localdisk(&account).await,
        Err(RegistryError::NotLocalDisk(_))
    ));
    assert_eq!(registry.accounts(h).await.unwrap().len(), 1);
    store.close().await;
}

// ---------------------------------------------------------------- opening

#[tokio::test]
async fn every_account_opens_on_its_own_or_has_a_reason() {
    let site = Site::new().await;
    let (store, _) = open_at(site.state.path()).await;
    let h = host(&store, "h").await;
    let disk = site.add_disk(&store, h, "disk").await;
    let lost_disk = site.add_disk(&store, h, "lost-disk").await;
    let folder = site.add_folder(&store, h, "folder").await;
    let lost_folder = site.add_folder(&store, h, "lost-folder").await;
    let odd_settings = site.add_folder(&store, h, "odd-settings").await;
    let bad_setting = site.add_folder(&store, h, "bad-setting").await;
    let removed = site.add_folder(&store, h, "removed").await;
    store.close().await;
    for name in ["lost-disk", "lost-folder"] {
        std::fs::remove_dir(site.root(name)).unwrap();
    }
    // What the library never writes: a layout this plugin does not know,
    // accounts with no storage or no settings row, and damaged settings.
    let root = |name: &str| {
        std::fs::create_dir(site.root(name)).unwrap();
        site.root(name).to_str().unwrap().to_owned()
    };
    let account = |id: i64| {
        format!(
            "INSERT INTO accounts (id, host_id, label, label_key, backend, created_at_ms) \
             VALUES ({id}, 1, 'x{id}', 'x{id}', '{FOLDER_ID}', 0);"
        )
    };
    let storage = |id: i64, root: &str, layout: i64| {
        format!(
            "INSERT INTO account_storage (account_id, plugin_id, storage_identity, layout) \
             VALUES ({id}, '{FOLDER_ID}', '{root}', {layout});"
        )
    };
    let settings = |id: i64| format!("INSERT INTO account_settings VALUES ({id}, '', 0);");
    site.raw(&format!(
        "{}{}{}{}{}{}{}{}{} \
         UPDATE account_settings SET settings = 'b=1&a=2' WHERE account_id = {}; \
         UPDATE account_settings SET settings = 'quota_bytes=lots' WHERE account_id = {}; \
         UPDATE accounts SET lifecycle = 'removed' WHERE id = {};",
        account(21),
        account(22),
        storage(22, &root("22"), 1),
        account(23),
        storage(23, &root("23"), 9),
        settings(23),
        account(24),
        storage(24, &root("24"), 1 << 32),
        settings(24),
        odd_settings.get(),
        bad_setting.get(),
        removed.get(),
    ))
    .await;

    let (store, _) = open_at(site.state.path()).await;
    let id = AccountId::new;
    let failed = |set: &BackendSet, account: AccountId, text: &str| {
        let reason = &set.unavailable()[&account];
        assert!(
            matches!(reason, AccountUnavailable::OpenFailed(e) if e.contains(text)),
            "{account:?}: {reason:?}"
        );
    };
    let set = open_set(&store, &with_folder()).await;
    assert!(set.get(disk).is_some() && set.get(folder).is_some());
    assert_eq!(
        set.unavailable().keys().copied().collect::<Vec<_>>(),
        [
            lost_disk,
            lost_folder,
            odd_settings,
            bad_setting,
            id(21),
            id(22),
            id(23),
            id(24)
        ]
    );
    for account in set.unavailable().keys() {
        assert!(set.get(*account).is_none());
    }
    failed(&set, lost_disk, "");
    failed(&set, lost_folder, "");
    failed(&set, odd_settings, "canonical");
    failed(&set, bad_setting, "quota_bytes");
    failed(&set, id(24), "layout is out of range");
    for (account, reason) in [
        (id(21), AccountUnavailable::ConfigurationMissing),
        (id(22), AccountUnavailable::ConfigurationMissing),
        (id(23), AccountUnavailable::LayoutUnsupported(9)),
    ] {
        assert_eq!(set.unavailable()[&account], reason);
    }
    assert!(set.get(removed).is_none(), "removed accounts are skipped");

    // Without the plugin, every one of its accounts has the same reason,
    // whatever else is wrong with it.
    for (plugins, reason) in [
        (
            without_folder(),
            AccountUnavailable::PluginMissing(FOLDER_ID.into()),
        ),
        (
            folder_disabled(),
            AccountUnavailable::PluginDisabled(FOLDER_ID.into()),
        ),
    ] {
        let set = open_set(&store, &plugins).await;
        assert!(set.get(disk).is_some());
        failed(&set, lost_disk, "");
        let others: BTreeSet<_> = set
            .unavailable()
            .iter()
            .filter(|(a, _)| **a != lost_disk)
            .map(|(_, r)| r.to_string())
            .collect();
        assert_eq!(others, BTreeSet::from([reason.to_string()]));
        assert_eq!(set.unavailable().len(), 9);
    }

    // The same accounts open once what was wrong is repaired.
    for name in ["lost-disk", "lost-folder"] {
        std::fs::create_dir(site.root(name)).unwrap();
    }
    let mut set = open_set(&store, &with_folder()).await;
    assert!(set.get(lost_disk).is_some() && set.get(lost_folder).is_some());

    // An account is either opened or unavailable, never both.
    let backend = set.get(disk).unwrap().clone();
    set.insert_unavailable(disk, AccountUnavailable::ConfigurationMissing);
    assert!(set.get(disk).is_none() && set.unavailable().contains_key(&disk));
    set.insert(disk, backend);
    assert!(set.get(disk).is_some() && !set.unavailable().contains_key(&disk));
    store.close().await;
}

/// Restart-based activation (decision D5): a running set keeps what it
/// opened; new accounts and changed settings count from the next start.
#[tokio::test]
async fn new_accounts_and_settings_take_effect_at_the_next_start() {
    let site = Site::new().await;
    let (store, _) = open_at(site.state.path()).await;
    let h = host(&store, "h").await;
    let first = site.add_folder(&store, h, "first").await;
    let limit = async |set: &BackendSet| {
        let quota = set.get(first).unwrap().quota().await.unwrap();
        quota.bytes.limit
    };
    let running = open_set(&store, &with_folder()).await;
    let second = site.add_folder(&store, h, "second").await;
    site.raw(&format!(
        "UPDATE account_settings SET settings = 'quota_bytes=5' WHERE account_id = {}",
        first.get()
    ))
    .await;
    assert!(running.get(second).is_none());
    assert_eq!(limit(&running).await, Limit::Finite(1 << 30));
    let restarted = open_set(&store, &with_folder()).await;
    assert!(restarted.get(second).is_some());
    assert_eq!(limit(&restarted).await, Limit::Finite(5));
    store.close().await;
}

// ---------------------------------------------------------------- service

#[tokio::test]
async fn unavailable_accounts_get_no_data_and_their_files_are_not_missing() {
    let site = Site::new().await;
    let (store, ns) = open_at(site.state.path()).await;
    let mixed = host(&store, "mixed").await;
    let folders = host(&store, "folders").await;
    for i in 0..5 {
        site.add_disk(&store, mixed, &format!("d{i}")).await;
        site.add_folder(&store, folders, &format!("f{i}")).await;
    }
    for i in 5..8 {
        site.add_folder(&store, mixed, &format!("m{i}")).await;
    }
    let pool = open_pool(&store, &with_folder()).await;
    let bytes = data(LEN, 1);
    put(&pool, "/both", &[mixed, folders], &bytes).await;
    put(&pool, "/folders-only", &[folders], &bytes).await;
    drop((pool, ns));
    store.close().await;

    for plugins in [without_folder(), folder_disabled()] {
        let (store, ns) = open_at(site.state.path()).await;
        let pool = open_pool(&store, &plugins).await;
        assert_eq!(read(&pool, "/both", LEN).await.unwrap(), bytes);
        // Known and listed, but not readable now: never "not found".
        assert_eq!(
            ns.stat(&p("/folders-only")).await.unwrap().size_bytes,
            Some(LEN)
        );
        let result = read(&pool, "/folders-only", LEN).await;
        assert!(
            matches!(result, Err(PoolError::NotEnoughShards { .. })),
            "{result:?}"
        );

        // Policies name hosts, never plugins: the host stays a target.
        let targets: Vec<HostId> = ns
            .write_targets(&p("/new"))
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(targets, [mixed, folders]);
        // New data goes to the five opened accounts of the mixed host only.
        let version = put(&pool, "/new", &targets, &bytes).await;
        let raw = raw_pool(&metadata_path(site.state.path())).await;
        let used: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT a.backend FROM shard_objects s JOIN accounts a \
             ON a.id = s.account_id WHERE s.version_id = ?",
        )
        .bind(version.get())
        .fetch_all(&raw)
        .await
        .unwrap();
        assert_eq!(used, ["localdisk"]);
        raw.close().await;
        let mut body = bytes.as_slice();
        assert!(matches!(
            pool.write(&[folders], LEN, &mut body).await,
            Err(PoolError::NoHostPlaced { .. })
        ));
        drop((pool, ns));
        store.close().await;
    }

    // With the plugin back, the same accounts serve the same data.
    let (store, _) = open_at(site.state.path()).await;
    let pool = open_pool(&store, &with_folder()).await;
    assert_eq!(read(&pool, "/folders-only", LEN).await.unwrap(), bytes);
    drop(pool);
    store.close().await;
}

/// An account the owner disabled is not unavailable: it is still opened,
/// read, and cleaned, and only gets no new data, at once.
#[tokio::test]
async fn accounts_disabled_by_the_owner_stay_readable_and_cleanable() {
    let site = Site::new().await;
    let (store, _) = open_at(site.state.path()).await;
    let h = host(&store, "h").await;
    let mut accounts = Vec::new();
    for i in 0..5 {
        accounts.push(site.add_folder(&store, h, &format!("f{i}")).await);
    }
    let pool = open_pool(&store, &with_folder()).await;
    let bytes = data(LEN, 1);
    put(&pool, "/f", &[h], &bytes).await;
    let staged = pool
        .write(&[h], LEN, &mut bytes.as_slice())
        .await
        .unwrap()
        .version;
    for account in &accounts {
        Registry::new(&store)
            .set_account_enabled(*account, false)
            .await
            .unwrap();
    }
    assert!(matches!(
        pool.write(&[h], LEN, &mut bytes.as_slice()).await,
        Err(PoolError::NoHostPlaced { .. })
    ));
    drop(pool);
    store.close().await;

    let (store, _) = open_at(site.state.path()).await;
    let set = open_set(&store, &with_folder()).await;
    assert!(set.unavailable().is_empty());
    let keys = Keyring::new(&store).load().await.unwrap();
    let (pool, report) = Pool::open(&store, keys, set, PoolOptions::default())
        .await
        .unwrap();
    assert_eq!(report.abandoned, [staged]);
    assert!(report.cleanup.removed > 0);
    assert_eq!(report.cleanup.remaining, 0);
    assert_eq!(read(&pool, "/f", LEN).await.unwrap(), bytes);
    drop(pool);
    store.close().await;
}

// -------------------------------------------------------- provider accounts

/// Decision D6: an account whose plugin needs it gets data only once its
/// provider account is confirmed, and no two accounts share one.
#[tokio::test]
async fn data_goes_only_to_accounts_with_their_own_confirmed_provider_account() {
    let site = Site::new().await;
    let (store, _) = open_at(site.state.path()).await;
    let registry = Registry::new(&store);
    let h = host(&store, "h").await;
    let mut ids = Vec::new();
    // The last one is a second folder of the first one's provider account.
    for (name, provider) in [
        ("a0", "p0"),
        ("a1", "p1"),
        ("a2", "p2"),
        ("a3", "p3"),
        ("a4", "p4"),
        ("again", "p0"),
    ] {
        let config = site.config(name);
        std::fs::write(site.root(name).join("provider-account"), provider).unwrap();
        let account = registry
            .add_plugin_account(h, name, &IDENTIFIED, &config)
            .await
            .unwrap();
        ids.push(account.id);
    }
    let other = host(&store, "other").await;
    let plain = site.add_folder(&store, other, "plain").await;
    let mut plugins = with_folder();
    plugins.add(&IDENTIFIED);
    let set = open_set(&store, &plugins).await;
    assert!(set.unavailable().is_empty(), "unconfirmed is still opened");
    let pool = open_pool(&store, &plugins).await;
    let bytes = data(LEN, 1);
    let refused = async || {
        let result = pool.write(&[h], LEN, &mut bytes.as_slice()).await;
        matches!(result, Err(PoolError::NoHostPlaced { .. }))
    };
    assert!(refused().await);

    // A backup is data too.
    let keys = Keyring::new(&store).load().await.unwrap();
    let (backups, _) = Backups::open(&store, keys, set.clone(), BackupOptions::default())
        .await
        .unwrap();
    backups.set_accounts(&[ids[0], plain]).await.unwrap();
    let report = backups.backup_now().await.unwrap();
    assert_eq!(report.stored, [Destination::Account(plain)]);
    assert!(report.failed[0].1.contains("not confirmed"), "{report:?}");
    let objects = |name: &str| {
        std::fs::read_dir(site.root(name).join("objects"))
            .unwrap()
            .count()
    };
    assert_eq!(objects("a0"), 0);

    // An unreachable provider confirms nothing.
    let backend = |id: AccountId| set.get(id).unwrap().clone();
    let confirmed = async |id: AccountId| {
        let account = registry.account(id).await.unwrap();
        match account.backend {
            AccountBackend::Plugin {
                config: PluginConfig::Stored(stored),
                ..
            } => stored.provider_account,
            other => panic!("{other:?}"),
        }
    };
    let offline = FaultyBackend::new(
        LocalDisk::open(LocalDiskConfig::new(site.root("a0")))
            .await
            .unwrap(),
        std::sync::Arc::new(cloude_pool::clock::SystemClock::new()),
    );
    offline.faults().set(Condition::Unavailable, None);
    let error = registry
        .confirm_provider_account(ids[0], &offline)
        .await
        .unwrap_err();
    assert!(matches!(error, RegistryError::Backend(_)), "{error}");
    offline.faults().clear(Condition::Unavailable);
    for identity in [None, Some("")] {
        offline.faults().set_provider_account(identity);
        let error = registry
            .confirm_provider_account(ids[0], &offline)
            .await
            .unwrap_err();
        assert!(
            matches!(error, RegistryError::NoProviderAccount(id) if id == ids[0]),
            "{error}"
        );
    }
    assert_eq!(confirmed(ids[0]).await, None);

    // Four confirmed accounts are one too few; the fifth counts at once.
    for (i, id) in ids[..5].iter().enumerate() {
        assert!(refused().await, "with {i} confirmed accounts");
        let identity = registry
            .confirm_provider_account(*id, backend(*id).as_ref())
            .await
            .unwrap();
        assert_eq!(identity, format!("p{i}"));
        assert_eq!(confirmed(*id).await, Some(identity));
    }
    let error = registry
        .confirm_provider_account(ids[5], backend(ids[5]).as_ref())
        .await
        .unwrap_err();
    assert!(
        matches!(error, RegistryError::ProviderAccountInUse { other } if other == ids[0]),
        "{error}"
    );
    assert_eq!(confirmed(ids[5]).await, None);
    put(&pool, "/f", &[h], &bytes).await;
    assert!((0..5).all(|i| objects(&format!("a{i}")) > 0));
    assert_eq!(objects("again"), 0);
    assert_eq!(
        backups.backup_now().await.unwrap().stored.len(),
        2,
        "the confirmed account takes backups"
    );

    // Confirmed once and for good.
    registry
        .confirm_provider_account(ids[0], backend(ids[0]).as_ref())
        .await
        .unwrap();
    offline.faults().set_provider_account(Some("p9"));
    let error = registry
        .confirm_provider_account(ids[0], &offline)
        .await
        .unwrap_err();
    assert!(matches!(error, RegistryError::ProviderAccountChanged(_)));
    assert_eq!(confirmed(ids[0]).await.as_deref(), Some("p0"));
    drop((pool, backups));
    store.close().await;

    // It survives a restart.
    let (store, _) = open_at(site.state.path()).await;
    let pool = open_pool(&store, &plugins).await;
    assert_eq!(read(&pool, "/f", LEN).await.unwrap(), bytes);
    put(&pool, "/g", &[h], &bytes).await;
    assert_eq!(objects("again"), 0);
    drop(pool);
    store.close().await;
}

// ---------------------------------------------------------------- recovery

/// Everything below `from`, with existing files of `to` left alone. Objects
/// are never rewritten, so this brings deleted ones back.
fn copy_missing(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_missing(&entry.path(), &target);
        } else if !target.exists() {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

type Rows = BTreeMap<String, Vec<String>>;

/// What one start did: its cleanup counters and every row afterwards.
struct Start {
    content: CleanupReport,
    backups: cloude_pool::backup::CleanupReport,
    abandoned: Vec<FileVersionId>,
    rows: Rows,
    /// (account, state) of each shard of the interrupted write.
    shards: BTreeSet<(i64, String)>,
    /// Accounts that still have reserved capacity.
    reserved: BTreeSet<i64>,
    /// (account, state) of each copy of the interrupted checkpoint.
    copies: BTreeSet<(i64, String)>,
}

async fn start(site: &Site, plugins: &PluginSet, staged: FileVersionId, both: &[u8]) -> Start {
    let (store, _) = open_at(site.state.path()).await;
    let set = open_set(&store, plugins).await;
    let keys = Keyring::new(&store).load().await.unwrap();
    let (pool, report) = Pool::open(&store, keys.clone(), set.clone(), PoolOptions::default())
        .await
        .unwrap();
    let (service, backups) = Backups::open(&store, keys, set, BackupOptions::default())
        .await
        .unwrap();
    assert_eq!(read(&pool, "/both", LEN).await.unwrap(), both);
    drop((pool, service));
    store.close().await;

    let raw = raw_pool(&metadata_path(site.state.path())).await;
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&raw)
            .await
            .unwrap();
    let shards: Vec<(i64, String)> =
        sqlx::query_as("SELECT account_id, state FROM shard_objects WHERE version_id = ?")
            .bind(staged.get())
            .fetch_all(&raw)
            .await
            .unwrap();
    let reserved: Vec<i64> =
        sqlx::query_scalar("SELECT account_id FROM capacity_reservations WHERE bytes > 0")
            .fetch_all(&raw)
            .await
            .unwrap();
    let copies: Vec<(i64, String)> =
        sqlx::query_as("SELECT account_id, state FROM checkpoint_copies WHERE seq = 2")
            .fetch_all(&raw)
            .await
            .unwrap();
    let result = Start {
        content: report.cleanup,
        backups,
        abandoned: report.abandoned,
        rows: rows(&raw, &tables).await.into_iter().collect(),
        shards: shards.into_iter().collect(),
        reserved: reserved.into_iter().collect(),
        copies: copies.into_iter().collect(),
    };
    raw.close().await;
    result
}

/// The comparison of ADR 0012 section 14. The same interrupted state is
/// started with the plugin, and without it; then again with it.
#[tokio::test]
async fn a_start_without_a_plugin_only_leaves_its_cleanup_pending() {
    let site = Site::new().await;
    let (store, _) = open_at(site.state.path()).await;
    let disks = host(&store, "disks").await;
    let folders = host(&store, "folders").await;
    let (mut disk_ids, mut folder_ids) = (Vec::new(), Vec::new());
    for i in 0..5 {
        disk_ids.push(site.add_disk(&store, disks, &format!("d{i}")).await);
        folder_ids.push(site.add_folder(&store, folders, &format!("f{i}")).await);
    }
    let both = data(LEN, 1);
    let pool = open_pool(&store, &with_folder()).await;
    put(&pool, "/both", &[disks, folders], &both).await;
    let keys = Keyring::new(&store).load().await.unwrap();
    let set = open_set(&store, &with_folder()).await;
    let (backups, _) = Backups::open(&store, keys, set, BackupOptions::default())
        .await
        .unwrap();
    backups
        .set_accounts(&[disk_ids[0], folder_ids[0]])
        .await
        .unwrap();
    for _ in 0..2 {
        backups.backup_now().await.unwrap();
    }
    // Interrupted: a write that was never committed, and a checkpoint whose
    // last step was not recorded.
    let staged = pool
        .write(&[disks, folders], LEN, &mut data(LEN, 2).as_slice())
        .await
        .unwrap()
        .version;
    drop((pool, backups));
    store.close().await;
    site.raw("UPDATE checkpoints SET state = 'writing' WHERE seq = 2")
        .await;

    let saved = tempfile::tempdir().unwrap();
    copy_missing(site.state.path(), &saved.path().join("state"));
    copy_missing(site.roots.path(), &saved.path().join("roots"));

    let without = start(&site, &without_folder(), staged, &both).await;
    let again = start(&site, &with_folder(), staged, &both).await;
    for suffix in ["", "-wal", "-shm"] {
        let db = format!("{}{suffix}", metadata_path(site.state.path()).display());
        let _ = std::fs::remove_file(db);
    }
    copy_missing(&saved.path().join("state"), site.state.path());
    copy_missing(&saved.path().join("roots"), site.roots.path());
    let with = start(&site, &with_folder(), staged, &both).await;

    // Both abandon the write and fail the checkpoint.
    assert_eq!(with.abandoned, [staged]);
    assert_eq!(without.abandoned, [staged]);
    assert_eq!(with.rows["checkpoints"], without.rows["checkpoints"]);
    assert_eq!(with.rows["file_versions"], without.rows["file_versions"]);
    // Only the plugin's half of the cleanup is pending.
    assert_eq!(with.content.remaining, 0);
    assert_eq!(without.content.removed, without.content.remaining);
    assert_eq!(without.content.removed * 2, with.content.removed);
    assert_eq!((with.backups.removed, with.backups.remaining), (2, 0));
    assert_eq!((without.backups.removed, without.backups.remaining), (1, 1));
    let state = |ids: &[AccountId], state: &str| {
        ids.iter()
            .map(|id| (id.get(), state.to_owned()))
            .collect::<BTreeSet<_>>()
    };
    let all = [disk_ids.clone(), folder_ids.clone()].concat();
    assert_eq!(with.shards, state(&all, "absent"));
    assert_eq!(
        without.shards,
        &state(&disk_ids, "absent") | &state(&folder_ids, "stored")
    );
    assert_eq!(with.copies, state(&[disk_ids[0], folder_ids[0]], "absent"));
    assert_eq!(
        without.copies,
        &state(&disk_ids[..1], "absent") | &state(&folder_ids[..1], "stored")
    );
    // Space is released where the objects are gone, and stays reserved
    // where they still exist.
    assert!(with.reserved.is_empty());
    assert_eq!(
        without.reserved,
        folder_ids.iter().map(|id| id.get()).collect()
    );
    // Nothing else differs.
    let differing: Vec<&str> = with
        .rows
        .iter()
        .filter(|(table, rows)| without.rows[*table] != **rows)
        .map(|(table, _)| table.as_str())
        .collect();
    assert_eq!(
        differing,
        [
            "capacity_reservations",
            "checkpoint_copies",
            "shard_objects"
        ]
    );

    // The plugin returns: the pending cleanup completes, and no trace of
    // the start without it is left.
    assert!(again.abandoned.is_empty());
    assert_eq!(again.content.removed, without.content.remaining);
    assert_eq!((again.content.remaining, again.backups.remaining), (0, 0));
    assert_eq!(again.rows, with.rows);
}

#[tokio::test]
async fn a_backup_to_an_unavailable_account_names_the_reason() {
    let site = Site::new().await;
    let (store, _) = open_at(site.state.path()).await;
    let h = host(&store, "h").await;
    let disk = site.add_disk(&store, h, "d").await;
    let folder = site.add_folder(&store, h, "f").await;
    let keys = Keyring::new(&store).load().await.unwrap();
    let set = open_set(&store, &without_folder()).await;
    let (backups, _) = Backups::open(&store, keys, set, BackupOptions::default())
        .await
        .unwrap();
    backups.set_accounts(&[disk, folder]).await.unwrap();
    let report = backups.backup_now().await.unwrap();
    assert!(report.stored.contains(&Destination::Account(disk)));
    assert!(
        report
            .failed
            .iter()
            .any(|(d, e)| *d == Destination::Account(folder)
                && e.contains("\"test.folder\" is not in this build")),
        "{report:?}"
    );
    drop(backups);
    store.close().await;
}

/// Restored into an empty directory by a build without a plugin its accounts
/// need: the restore succeeds, those accounts have a reason and are not lost,
/// nothing is stored again or deleted for them, and with the plugin back
/// everything is there.
#[tokio::test]
async fn a_restore_without_a_plugin_loses_nothing() {
    let site = Site::new().await;
    let (store, ns) = open_at(site.state.path()).await;
    let disks = host(&store, "disks").await;
    let folders = host(&store, "folders").await;
    let mut folder_ids = BTreeSet::new();
    for i in 0..5 {
        site.add_disk(&store, disks, &format!("d{i}")).await;
        folder_ids.insert(site.add_folder(&store, folders, &format!("f{i}")).await);
    }
    let pool = Arc::new(open_pool(&store, &with_folder()).await);
    let (both, one) = (data(LEN, 1), data(LEN, 2));
    put(&pool, "/both", &[disks, folders], &both).await;
    ns.create_dir(&p("/only")).await.unwrap();
    ns.set_mirror_choice(
        &p("/only"),
        disks,
        Some(MirrorChoice::Exclude),
        &Actor::system(),
    )
    .await
    .unwrap();
    put(&pool, "/only/folders", &[folders], &one).await;
    let keys = Keyring::new(&store).load().await.unwrap();
    let set = open_set(&store, &with_folder()).await;
    let (backups, _) = Backups::open(&store, keys, set, BackupOptions::default())
        .await
        .unwrap();
    let kept = tempfile::tempdir().unwrap();
    backups.set_local_dir(Some(kept.path())).await.unwrap();
    backups.backup_now().await.unwrap();
    drop((pool, backups));
    store.close().await;
    let objects = || -> usize {
        (0..5)
            .flat_map(|i| [format!("d{i}/objects"), format!("f{i}/objects")])
            .map(|dir| std::fs::read_dir(site.root(&dir)).unwrap().count())
            .sum()
    };
    let before = objects();

    let new = tempfile::tempdir().unwrap();
    let lock = StateLock::acquire(&Config::new(new.path()).unwrap()).unwrap();
    let source = open_local_backup_dir(kept.path()).await.unwrap();
    let (store, _) = restore(lock, ReadConnections::default(), &site.recovery, &[source])
        .await
        .unwrap();
    let pool = Arc::new(open_pool(&store, &without_folder()).await);
    let out = pool.backends().unavailable();
    assert_eq!(out.keys().copied().collect::<BTreeSet<_>>(), folder_ids);
    for reason in out.values() {
        assert!(
            matches!(reason, AccountUnavailable::PluginMissing(_)),
            "{reason}"
        );
    }
    assert!(read(&pool, "/both", LEN).await.unwrap() == both);
    let missing = read(&pool, "/only/folders", LEN).await.unwrap_err();
    assert!(
        matches!(missing, PoolError::NotEnoughShards { found: 0, .. }),
        "{missing}"
    );
    let mirrors = Mirrors::open(&store, Arc::clone(&pool)).await.unwrap();
    let day = 24 * 3600 * 1000;
    let soon = 1_900_000_000_000;
    for i in 0..3 {
        assert!(mirrors.step(soon + i * day).await.unwrap().is_empty());
        mirrors.scrub(soon + i * day).await.unwrap();
        assert!(mirrors.reclaim(soon + i * day).await.unwrap().held);
    }
    assert_eq!(objects(), before);
    let raw = raw_pool(&metadata_path(new.path())).await;
    let damaged: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM shard_objects WHERE damage IS NOT NULL OR state <> 'stored'",
    )
    .fetch_one(&raw)
    .await
    .unwrap();
    raw.close().await;
    assert_eq!(damaged, 0, "out of reach is neither lost nor damaged");
    drop((mirrors, pool));
    store.close().await;

    let (store, _) = open_at(new.path()).await;
    let pool = open_pool(&store, &with_folder()).await;
    assert!(pool.backends().unavailable().is_empty());
    assert!(read(&pool, "/both", LEN).await.unwrap() == both);
    assert!(read(&pool, "/only/folders", LEN).await.unwrap() == one);
}
