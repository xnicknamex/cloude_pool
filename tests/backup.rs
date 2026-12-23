//! Data-key storage, metadata checkpoints to a local directory and/or
//! accounts, retention, interrupted backups, and restore into an empty state
//! directory with only the recovery key.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cloude_pool::backup::{
    BackupError, BackupOptions, BackupSettings, Backups, Destination, RestoreReport,
    open_local_backup_dir, restore,
};
use cloude_pool::clock::{Clock, FakeClock};
use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::hosts::{
    AccountId, Backend, Condition, Faults, FaultyBackend, HostId, LocalDiskConfig, Registry,
};
use cloude_pool::keys::{KEYFILE_NAME, KeyError, Keyring, RecoveryKey};
use cloude_pool::metadata::MetadataStore;
use cloude_pool::namespace::{Actor, CommitPrecondition, MirrorChoice, Namespace};
use cloude_pool::state::StateLock;
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions};
use common::{TestPool, data, names, p, raw_pool};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

struct World {
    pool: TestPool,
    roots: tempfile::TempDir,
    local: tempfile::TempDir,
    clock: Arc<FakeClock>,
    faults: HashMap<AccountId, Arc<Faults>>,
    content_host: HostId,
    /// Accounts of a second host, used only as backup destinations.
    backup_accounts: Vec<AccountId>,
    roots_of: HashMap<AccountId, PathBuf>,
    keys: PoolKeys,
    recovery: RecoveryKey,
    content: Option<Pool>,
    backups: Option<Backups>,
}

impl World {
    async fn new() -> Self {
        let pool = TestPool::new().await;
        let (keys, recovery) = Keyring::new(&pool.store).initialize().await.unwrap();
        let mut w = Self {
            pool,
            roots: tempfile::tempdir().unwrap(),
            local: tempfile::tempdir().unwrap(),
            clock: Arc::new(FakeClock::new(1_000)),
            faults: HashMap::new(),
            content_host: HostId::new(0),
            backup_accounts: Vec::new(),
            roots_of: HashMap::new(),
            keys,
            recovery,
            content: None,
            backups: None,
        };
        w.content_host = w.host("h", 5).await;
        let b = w.host("b", 2).await;
        w.backup_accounts = Registry::new(&w.pool.store)
            .accounts(b)
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.id)
            .collect();
        w
    }

    async fn host(&mut self, label: &str, accounts: usize) -> HostId {
        let registry = Registry::new(&self.pool.store);
        let ledger = CapacityLedger::new(&self.pool.store);
        let host = common::target_host(&self.pool.store, label).await;
        for i in 0..accounts {
            let root = self.roots.path().join(format!("{label}-{i}"));
            std::fs::create_dir_all(&root).unwrap();
            let mut config = LocalDiskConfig::new(root.clone());
            config.quota_bytes = Some(1 << 30);
            config.max_objects = Some(100_000);
            config.max_object_bytes = Some(256 * MIB);
            let account = registry
                .add_localdisk_account(host.id, &format!("a{i}"), config)
                .await
                .unwrap();
            let disk = registry.open_localdisk(&account).await.unwrap();
            ledger
                .record(
                    account.id,
                    &disk.quota().await.unwrap(),
                    &disk.capabilities(),
                )
                .await
                .unwrap();
            self.roots_of.insert(account.id, root);
        }
        host.id
    }

    /// Opens content and backup services over fresh fault wrappers.
    async fn open(&mut self, frames_per_part: u32) -> cloude_pool::backup::CleanupReport {
        let registry = Registry::new(&self.pool.store);
        let mut set = BackendSet::new();
        self.faults.clear();
        for host in registry.hosts().await.unwrap() {
            for account in registry.accounts(host.id).await.unwrap() {
                let disk = registry.open_localdisk(&account).await.unwrap();
                let faulty = FaultyBackend::new(disk, Arc::clone(&self.clock) as Arc<dyn Clock>);
                self.faults.insert(account.id, faulty.faults());
                set.insert(account.id, Arc::new(faulty));
            }
        }
        let options = PoolOptions {
            frames_per_stripe: Some(4),
            ..PoolOptions::default()
        };
        let (content, _) = Pool::open(&self.pool.store, self.keys.clone(), set.clone(), options)
            .await
            .unwrap();
        let (backups, cleanup) = Backups::open(
            &self.pool.store,
            self.keys.clone(),
            set,
            BackupOptions { frames_per_part },
        )
        .await
        .unwrap();
        self.content = Some(content);
        self.backups = Some(backups);
        cleanup
    }

    fn backups(&self) -> &Backups {
        self.backups.as_ref().unwrap()
    }

    async fn restart(mut self) -> Self {
        self.content = None;
        self.backups = None;
        self.pool = self.pool.restart().await;
        self
    }

    async fn put_file(&self, path: &str, bytes: &[u8]) {
        let content = self.content.as_ref().unwrap();
        let mut body = bytes;
        let version = content
            .write(&[self.content_host], bytes.len() as u64, &mut body)
            .await
            .unwrap()
            .version;
        content
            .commit(version, &p(path), CommitPrecondition::Any)
            .await
            .unwrap();
    }

    /// A tree with empty directories and two files; returns the files.
    async fn populate(&self) -> Vec<(&'static str, Vec<u8>)> {
        let ns = &self.pool.ns;
        ns.create_dir(&p("/docs")).await.unwrap();
        ns.create_dir(&p("/docs/inner-empty")).await.unwrap();
        ns.create_dir(&p("/empty")).await.unwrap();
        let files = vec![
            ("/docs/a.bin", data(300 * KIB, 1)),
            ("/b.bin", data(MIB + 5, 2)),
        ];
        for (path, bytes) in &files {
            self.put_file(path, bytes).await;
        }
        files
    }

    async fn configure(&self, local: bool, accounts: &[AccountId]) {
        let dir = local.then(|| self.local.path());
        self.backups().set_local_dir(dir).await.unwrap();
        self.backups().set_accounts(accounts).await.unwrap();
    }

    async fn local_source(&self) -> Arc<dyn Backend> {
        open_local_backup_dir(self.local.path()).await.unwrap()
    }

    async fn account_source(&self, account: AccountId) -> Arc<dyn Backend> {
        let registry = Registry::new(&self.pool.store);
        let account = registry.account(account).await.unwrap();
        Arc::new(registry.open_localdisk(&account).await.unwrap())
    }

    fn local_objects(&self) -> PathBuf {
        self.local.path().join("objects")
    }

    fn account_objects(&self, account: AccountId) -> PathBuf {
        self.roots_of[&account].join("objects")
    }
}

/// Names of backup objects (parts and envelopes) in an objects directory.
fn backup_objects(dir: &Path, prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|n| n.starts_with(prefix))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// The part object of checkpoint `seq`, stripe `stripe`.
fn part(dir: &Path, seq: u64, stripe: u64) -> PathBuf {
    let suffix = format!("-s{stripe}");
    let infix = format!("-c{seq}-");
    let name = backup_objects(dir, "cpb-")
        .into_iter()
        .find(|n| n.contains(&infix) && n.ends_with(&suffix))
        .unwrap_or_else(|| panic!("no part c{seq} s{stripe} in {}", dir.display()));
    dir.join(name)
}

fn flip_byte(path: &Path, offset: u64) {
    // Owner write only: other permission bits stay as they are.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o200)).unwrap();
    }
    let mut bytes = std::fs::read(path).unwrap();
    bytes[offset as usize] ^= 0x40;
    std::fs::write(path, bytes).unwrap();
}

fn remove(path: &Path) {
    std::fs::remove_file(path).unwrap();
}

/// Restores into a new state directory.
async fn restore_into(
    recovery: &RecoveryKey,
    sources: &[Arc<dyn Backend>],
) -> Result<(tempfile::TempDir, MetadataStore, RestoreReport), BackupError> {
    let dir = tempfile::tempdir().unwrap();
    let lock = StateLock::acquire(&Config::new(dir.path()).unwrap()).unwrap();
    let (store, report) = restore(lock, ReadConnections::default(), recovery, sources).await?;
    Ok((dir, store, report))
}

/// The restored store has the tree, a working key file, and readable files.
async fn assert_restored(store: &MetadataStore, files: &[(&str, Vec<u8>)]) {
    let ns = Namespace::new(store);
    assert_eq!(names(&ns, "/").await, ["b.bin", "docs", "empty"]);
    assert_eq!(names(&ns, "/docs").await, ["a.bin", "inner-empty"]);
    assert!(names(&ns, "/empty").await.is_empty());
    let keys = Keyring::new(store).load().await.unwrap();
    let registry = Registry::new(store);
    let set = BackendSet::open_localdisk(&registry).await.unwrap();
    let (content, _) = Pool::open(store, keys, set, PoolOptions::default())
        .await
        .unwrap();
    for (path, bytes) in files {
        let mut out = Vec::new();
        content
            .read_path(&p(path), 0..bytes.len() as u64, &mut out)
            .await
            .unwrap();
        assert!(out == *bytes, "{path} differs after restore");
    }
}

/// The choices and targets of the root and of a folder with its own.
async fn policy_of(ns: &Namespace) -> Vec<(BTreeMap<HostId, MirrorChoice>, BTreeSet<HostId>)> {
    let mut out = Vec::new();
    for path in ["/", "/docs"] {
        let choices = ns.mirror_choices(&p(path)).await.unwrap();
        out.push((choices, ns.write_targets(&p(path)).await.unwrap()));
    }
    out
}

async fn checkpoint_states(w: &World) -> Vec<(i64, String)> {
    let pool = raw_pool(&w.pool.dir.path().join("metadata.sqlite3")).await;
    let rows = sqlx::query_as("SELECT seq, state FROM checkpoints ORDER BY seq")
        .fetch_all(&pool)
        .await
        .unwrap();
    pool.close().await;
    rows
}

// ---------------------------------------------------------------- keys

#[tokio::test]
async fn keys_initialize_once_and_load_after_restart() {
    let t = TestPool::new().await;
    let keyring = Keyring::new(&t.store);
    assert!(matches!(
        keyring.load().await,
        Err(KeyError::NotInitialized)
    ));
    let (keys, recovery) = keyring.initialize().await.unwrap();
    assert!(matches!(
        keyring.initialize().await,
        Err(KeyError::AlreadyInitialized)
    ));
    let text = recovery.to_text();
    assert_eq!(text.len(), 55 + 10, "eleven groups of five");
    assert_eq!(format!("{recovery:?}"), "RecoveryKey(..)");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(t.dir.path().join(KEYFILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let t = t.restart().await;
    let loaded = Keyring::new(&t.store).load().await.unwrap();
    assert_eq!(loaded.key_id(), keys.key_id());
}

#[tokio::test]
async fn a_lost_damaged_or_foreign_key_file_is_refused_and_recovered() {
    let t = TestPool::new().await;
    let keyring = Keyring::new(&t.store);
    let (_, recovery) = keyring.initialize().await.unwrap();
    let keyfile = t.dir.path().join(KEYFILE_NAME);
    let good = std::fs::read(&keyfile).unwrap();

    remove(&keyfile);
    assert!(matches!(
        keyring.load().await,
        Err(KeyError::KeyfileMissing(_))
    ));
    keyring.recover_keyfile(&recovery).await.unwrap();
    assert_eq!(std::fs::read(&keyfile).unwrap(), good);
    keyring.load().await.unwrap();

    flip_byte(&keyfile, 20);
    assert!(matches!(
        keyring.load().await,
        Err(KeyError::KeyfileCorrupt(_))
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&keyfile, &good).unwrap();
        std::fs::set_permissions(&keyfile, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            keyring.load().await,
            Err(KeyError::KeyfilePermissions(_))
        ));
    }

    // This pool and key id, a well-formed file, but another key.
    {
        use sha2::{Digest, Sha256};
        let mut forged = good[..60].to_vec();
        for byte in &mut forged[28..60] {
            *byte ^= 0x5a;
        }
        let sum = Sha256::digest(&forged);
        forged.extend_from_slice(&sum);
        std::fs::write(&keyfile, &forged).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&keyfile, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(matches!(
            keyring.load().await,
            Err(KeyError::KeyfileMismatch)
        ));
    }

    // Another pool's key file, and another pool's recovery key.
    let other = TestPool::new().await;
    let (_, other_recovery) = Keyring::new(&other.store).initialize().await.unwrap();
    remove(&keyfile);
    std::fs::copy(other.dir.path().join(KEYFILE_NAME), &keyfile).unwrap();
    assert!(matches!(
        keyring.load().await,
        Err(KeyError::KeyfileMismatch)
    ));
    assert!(matches!(
        keyring.recover_keyfile(&other_recovery).await,
        Err(KeyError::WrongRecoveryKey)
    ));
    let parsed = RecoveryKey::parse(&recovery.to_text().to_lowercase()).unwrap();
    keyring.recover_keyfile(&parsed).await.unwrap();
    keyring.load().await.unwrap();
}

/// The key file may be the last copy of another pool's key, for example
/// after that pool's database was lost.
#[tokio::test]
async fn initialization_and_restore_keep_a_key_file_that_is_not_this_pools() {
    let other = TestPool::new().await;
    Keyring::new(&other.store).initialize().await.unwrap();
    let foreign = std::fs::read(other.dir.path().join(KEYFILE_NAME)).unwrap();
    let place = |dir: &Path, bytes: &[u8]| {
        let keyfile = dir.join(KEYFILE_NAME);
        // Copied for its owner-only mode.
        std::fs::copy(other.dir.path().join(KEYFILE_NAME), &keyfile).unwrap();
        std::fs::write(&keyfile, bytes).unwrap();
        keyfile
    };

    let t = TestPool::new().await;
    let keyring = Keyring::new(&t.store);
    for bytes in [&foreign[..], &foreign[..30]] {
        let keyfile = place(t.dir.path(), bytes);
        assert!(matches!(
            keyring.initialize().await,
            Err(KeyError::KeyfileOccupied(_))
        ));
        assert_eq!(std::fs::read(&keyfile).unwrap(), bytes);
        assert!(matches!(
            keyring.load().await,
            Err(KeyError::NotInitialized)
        ));
    }
    remove(&t.dir.path().join(KEYFILE_NAME));

    // This pool's own file without a keyring row: an initialization that
    // ended before its commit. The next one replaces it.
    let failed = keyring
        .initialize_showing(|_| Err(std::io::Error::other("no terminal")))
        .await;
    assert!(matches!(failed, Err(KeyError::RecoveryKeyNotShown(_))));
    assert!(t.dir.path().join(KEYFILE_NAME).exists());
    keyring.initialize().await.unwrap();
    keyring.load().await.unwrap();

    let mut w = World::new().await;
    w.open(256).await;
    w.configure(true, &[]).await;
    w.backups().backup_now().await.unwrap();
    let state = tempfile::tempdir().unwrap();
    let keyfile = place(state.path(), &foreign);
    let result = restore(
        StateLock::acquire(&Config::new(state.path()).unwrap()).unwrap(),
        ReadConnections::default(),
        &w.recovery,
        &[w.local_source().await],
    )
    .await;
    assert!(matches!(
        result,
        Err(BackupError::Key(KeyError::KeyfileOccupied(_)))
    ));
    assert_eq!(std::fs::read(&keyfile).unwrap(), foreign);
    assert!(!state.path().join("metadata.sqlite3").exists());
}

// ---------------------------------------------------------------- settings

#[tokio::test]
async fn settings_are_validated_and_backups_start_off() {
    let mut w = World::new().await;
    w.open(256).await;
    let b = w.backups();
    assert_eq!(
        b.settings().await.unwrap(),
        BackupSettings {
            local_dir: None,
            accounts: Vec::new(),
            keep_last: 7,
            schedule_minutes: Some(1440),
        }
    );
    assert!(matches!(
        b.backup_now().await,
        Err(BackupError::NotConfigured)
    ));
    let state = w.pool.dir.path().to_path_buf();
    let account_root = w.roots_of[&w.backup_accounts[0]].clone();
    let missing = w.local.path().join("missing");
    for (dir, overlap) in [
        (PathBuf::from("relative/dir"), false),
        (missing, false),
        (state.join(KEYFILE_NAME), false),
        (state.clone(), true),
        (account_root.join("objects"), true),
        // A parent of account roots, and a parent of the state directory.
        (w.roots.path().to_path_buf(), true),
        (state.parent().unwrap().to_path_buf(), true),
    ] {
        let result = b.set_local_dir(Some(&dir)).await;
        if overlap {
            assert!(
                matches!(result, Err(BackupError::LocalDirOverlaps { .. })),
                "{dir:?}: {result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(BackupError::InvalidLocalDir { .. })),
                "{dir:?}: {result:?}"
            );
        }
    }
    let nested = w.local.path().join("inner");
    std::fs::create_dir(&nested).unwrap();
    assert!(matches!(
        b.set_accounts(&[AccountId::new(999)]).await,
        Err(BackupError::AccountNotFound(_))
    ));
    for bad in [0, 1001] {
        assert!(matches!(
            b.set_keep_last(bad).await,
            Err(BackupError::InvalidKeepLast)
        ));
    }
    b.set_local_dir(Some(&nested)).await.unwrap();
    b.set_accounts(&[
        w.backup_accounts[1],
        w.backup_accounts[0],
        w.backup_accounts[1],
    ])
    .await
    .unwrap();
    b.set_keep_last(3).await.unwrap();
    let mut accounts = w.backup_accounts.clone();
    accounts.sort();
    assert_eq!(
        b.settings().await.unwrap(),
        BackupSettings {
            local_dir: Some(nested.canonicalize().unwrap()),
            accounts,
            keep_last: 3,
            schedule_minutes: Some(1440),
        }
    );
    b.set_local_dir(None).await.unwrap();
    b.set_accounts(&[]).await.unwrap();
    assert!(matches!(
        b.backup_now().await,
        Err(BackupError::NotConfigured)
    ));

    // Settings survive a restart; a second service on one store is refused.
    let w = w.restart().await;
    assert_eq!(
        Backups::open(
            &w.pool.store,
            w.keys.clone(),
            BackendSet::new(),
            BackupOptions::default()
        )
        .await
        .unwrap()
        .0
        .settings()
        .await
        .unwrap()
        .keep_last,
        3
    );
    assert!(matches!(
        Backups::open(
            &w.pool.store,
            w.keys.clone(),
            BackendSet::new(),
            BackupOptions::default()
        )
        .await,
        Err(BackupError::AlreadyOpen)
    ));
}

#[tokio::test]
async fn the_service_refuses_keys_of_another_pool_and_uninitialized_stores() {
    let t = TestPool::new().await;
    let other = TestPool::new().await;
    let (foreign, _) = Keyring::new(&other.store).initialize().await.unwrap();
    assert!(matches!(
        Backups::open(
            &t.store,
            foreign.clone(),
            BackendSet::new(),
            BackupOptions::default()
        )
        .await,
        Err(BackupError::Key(KeyError::NotInitialized))
    ));
    let t2 = TestPool::new().await;
    Keyring::new(&t2.store).initialize().await.unwrap();
    assert!(matches!(
        Backups::open(
            &t2.store,
            foreign,
            BackendSet::new(),
            BackupOptions::default()
        )
        .await,
        Err(BackupError::KeyMismatch)
    ));
    let t3 = TestPool::new().await;
    let (keys, _) = Keyring::new(&t3.store).initialize().await.unwrap();
    assert!(matches!(
        Backups::open(
            &t3.store,
            keys,
            BackendSet::new(),
            BackupOptions { frames_per_part: 0 }
        )
        .await,
        Err(BackupError::InvalidOption(_))
    ));
}

// ---------------------------------------------------------------- backup and restore

#[tokio::test]
async fn a_local_backup_restores_the_tree_keys_and_content() {
    let mut w = World::new().await;
    w.open(256).await;
    let files = w.populate().await;
    let second = HostId::new(w.content_host.get() + 1);
    w.pool
        .ns
        .set_mirror_choice(
            &p("/docs"),
            second,
            Some(MirrorChoice::Exclude),
            &Actor::system(),
        )
        .await
        .unwrap();
    let policy = policy_of(&w.pool.ns).await;
    w.configure(true, &[]).await;
    let report = w.backups().backup_now().await.unwrap();
    assert_eq!(report.seq, 1);
    assert_eq!(report.parts, 1);
    assert!(report.failed.is_empty());
    assert_eq!(
        report.stored,
        [Destination::Local(w.local.path().canonicalize().unwrap())]
    );
    assert_eq!(backup_objects(&w.local_objects(), "cpe-").len(), 1);
    assert_eq!(backup_objects(&w.local_objects(), "cpb-").len(), 1);

    let (_dir, store, restored) = restore_into(&w.recovery, &[w.local_source().await])
        .await
        .unwrap();
    assert_eq!((restored.checkpoint, restored.highest_seen), (1, 1));
    assert!(restored.skipped.is_empty());
    assert_restored(&store, &files).await;
    let restored_policy = policy_of(&Namespace::new(&store)).await;
    assert_eq!(restored_policy, policy, "the mirror policy too");
    assert_eq!((policy[0].1.len(), policy[1].1.len()), (2, 1));
    // The restored database records the restore and the checkpoint.
    let pool = raw_pool(&_dir.path().join("metadata.sqlite3")).await;
    let row: (i64, i64) = sqlx::query_as("SELECT checkpoint_seq, highest_seen_seq FROM restores")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row, (1, 1));
    let state: String = sqlx::query_scalar("SELECT state FROM checkpoints WHERE seq = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "complete");
    pool.close().await;
}

#[tokio::test]
async fn account_backups_restore_from_any_one_account() {
    let mut w = World::new().await;
    w.open(256).await;
    let files = w.populate().await;
    let accounts = w.backup_accounts.clone();
    w.configure(false, &accounts).await;
    let report = w.backups().backup_now().await.unwrap();
    assert_eq!(report.stored.len(), 2);
    assert!(backup_objects(&w.local_objects(), "cpb-").is_empty());
    for account in &accounts {
        assert_eq!(
            backup_objects(&w.account_objects(*account), "cpb-").len(),
            1
        );
        assert_eq!(
            backup_objects(&w.account_objects(*account), "cpe-").len(),
            1
        );
    }
    // Content accounts hold no backup objects.
    for account in Registry::new(&w.pool.store)
        .accounts(w.content_host)
        .await
        .unwrap()
    {
        let objects = w.account_objects(account.id);
        assert!(backup_objects(&objects, "cpb-").is_empty());
        assert!(backup_objects(&objects, "cpe-").is_empty());
    }
    for account in &accounts {
        let source = w.account_source(*account).await;
        let (_dir, store, _) = restore_into(&w.recovery, &[source]).await.unwrap();
        assert_restored(&store, &files).await;
    }
}

#[tokio::test]
async fn both_kinds_of_destination_hold_full_copies() {
    let mut w = World::new().await;
    w.open(256).await;
    let files = w.populate().await;
    let account = w.backup_accounts[0];
    w.configure(true, &[account]).await;
    let report = w.backups().backup_now().await.unwrap();
    assert_eq!(report.stored.len(), 2);
    assert!(report.stored.contains(&Destination::Account(account)));
    let (_d1, local_store, _) = restore_into(&w.recovery, &[w.local_source().await])
        .await
        .unwrap();
    assert_restored(&local_store, &files).await;
    let (_d2, account_store, _) = restore_into(&w.recovery, &[w.account_source(account).await])
        .await
        .unwrap();
    assert_restored(&account_store, &files).await;
}

#[tokio::test]
async fn damaged_parts_are_replaced_by_copies_at_other_sources() {
    let mut w = World::new().await;
    // One 64 KiB frame per part: the snapshot spans several parts.
    w.open(1).await;
    let files = w.populate().await;
    let account = w.backup_accounts[0];
    w.configure(true, &[account]).await;
    let report = w.backups().backup_now().await.unwrap();
    assert!(report.parts >= 3, "{} parts", report.parts);
    assert_eq!(
        backup_objects(&w.local_objects(), "cpb-").len() as u64,
        report.parts
    );

    // Part 0 damaged locally, part 1 missing at the account.
    flip_byte(&part(&w.local_objects(), 1, 0), 200);
    remove(&part(&w.account_objects(account), 1, 1));

    let local = w.local_source().await;
    let remote = w.account_source(account).await;
    for alone in [&local, &remote] {
        let result = restore_into(&w.recovery, &[Arc::clone(alone)]).await;
        let Err(BackupError::NoUsableCheckpoint { skipped }) = result else {
            panic!(
                "restored from one damaged source: {:?}",
                result.map(|r| r.2)
            );
        };
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, 1);
    }
    let (_dir, store, report) = restore_into(&w.recovery, &[local, remote]).await.unwrap();
    assert_eq!(report.checkpoint, 1);
    assert_restored(&store, &files).await;
}

#[tokio::test]
async fn a_part_with_a_damaged_trailer_is_not_used() {
    let mut w = World::new().await;
    w.open(256).await;
    w.populate().await;
    w.configure(true, &[]).await;
    w.backups().backup_now().await.unwrap();
    // Every frame still authenticates; only the object MAC is wrong.
    let path = part(&w.local_objects(), 1, 0);
    let len = std::fs::metadata(&path).unwrap().len();
    flip_byte(&path, len - 1);
    let result = restore_into(&w.recovery, &[w.local_source().await]).await;
    let Err(BackupError::NoUsableCheckpoint { skipped }) = result else {
        panic!("restored from a damaged part: {:?}", result.map(|r| r.2));
    };
    assert_eq!(skipped.len(), 1);
}

#[tokio::test]
async fn restore_falls_back_past_a_damaged_newest_checkpoint_and_numbers_above_it() {
    let mut w = World::new().await;
    w.open(256).await;
    let files = w.populate().await;
    w.configure(true, &[]).await;
    assert_eq!(w.backups().backup_now().await.unwrap().seq, 1);
    w.pool.ns.create_dir(&p("/later")).await.unwrap();
    assert_eq!(w.backups().backup_now().await.unwrap().seq, 2);
    // Both intact: the newest wins.
    let (_d, newest, report) = restore_into(&w.recovery, &[w.local_source().await])
        .await
        .unwrap();
    assert_eq!(report.checkpoint, 2);
    assert!(
        names(&Namespace::new(&newest), "/")
            .await
            .contains(&"later".to_owned())
    );
    flip_byte(&part(&w.local_objects(), 2, 0), 150);

    let (dir, store, report) = restore_into(&w.recovery, &[w.local_source().await])
        .await
        .unwrap();
    assert_eq!((report.checkpoint, report.highest_seen), (1, 2));
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].0, 2);
    // The tree is the older one, without /later.
    assert_restored(&store, &files).await;

    // The next checkpoint from the restored pool does not reuse seq 2.
    let keys = Keyring::new(&store).load().await.unwrap();
    let (backups, _) = Backups::open(&store, keys, BackendSet::new(), BackupOptions::default())
        .await
        .unwrap();
    assert_eq!(backups.backup_now().await.unwrap().seq, 3);
    drop(dir);
}

#[tokio::test]
async fn retention_keeps_the_newest_checkpoints_and_deletes_the_rest() {
    let mut w = World::new().await;
    w.open(256).await;
    w.populate().await;
    let account = w.backup_accounts[0];
    w.configure(true, &[account]).await;
    w.backups().set_keep_last(2).await.unwrap();
    let mut retired = Vec::new();
    for seq in 1..=4 {
        w.pool.ns.create_dir(&p(&format!("/d{seq}"))).await.unwrap();
        let report = w.backups().backup_now().await.unwrap();
        assert_eq!(report.seq, seq);
        retired.extend(report.retired);
        assert_eq!(report.cleanup.remaining, 0);
    }
    assert_eq!(retired, [1, 2]);
    for dir in [w.local_objects(), w.account_objects(account)] {
        let parts = backup_objects(&dir, "cpb-");
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(
            parts
                .iter()
                .all(|n| n.contains("-c3-") || n.contains("-c4-"))
        );
        assert_eq!(backup_objects(&dir, "cpe-").len(), 1);
    }
    assert_eq!(
        checkpoint_states(&w).await,
        [
            (1, "retired".into()),
            (2, "retired".into()),
            (3, "complete".into()),
            (4, "complete".into())
        ]
    );
}

#[tokio::test]
async fn an_unreachable_destination_is_reported_and_others_still_count() {
    let mut w = World::new().await;
    w.open(256).await;
    w.populate().await;
    let [a, b] = [w.backup_accounts[0], w.backup_accounts[1]];
    w.configure(true, &[a, b]).await;
    w.faults[&b].set(Condition::Unavailable, None);
    let report = w.backups().backup_now().await.unwrap();
    assert_eq!(report.stored.len(), 2);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, Destination::Account(b));

    // With every destination unreachable the checkpoint fails.
    w.configure(false, &[b]).await;
    let report = w.backups().backup_now().await.unwrap();
    assert!(report.stored.is_empty());
    assert_eq!(
        checkpoint_states(&w).await,
        [(1, "complete".into()), (2, "failed".into())]
    );
}

#[tokio::test]
async fn an_interrupted_backup_is_failed_and_its_objects_deleted_at_reopen() {
    let mut w = World::new().await;
    w.open(1).await;
    w.populate().await;
    let account = w.backup_accounts[0];
    w.configure(true, &[account]).await;
    // A larger database: many one-frame parts.
    for i in 0..300 {
        w.pool
            .ns
            .create_dir(&p(&format!("/dir-with-a-long-name-{i:04}")))
            .await
            .unwrap();
    }
    // Once the first part is stored, every new request to the account waits
    // for a fake clock that never moves; the local copy runs one part ahead.
    let backup = w.backups().backup_now();
    let local_parts = async {
        let mut stalled = false;
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let parts = backup_objects(&w.local_objects(), "cpb-").len();
            if stalled && parts >= 2 {
                break;
            }
            if parts >= 1 && !stalled {
                w.faults[&account].set_latency(Duration::from_secs(3600));
                stalled = true;
            }
        }
    };
    let watched = async {
        tokio::select! {
            () = local_parts => {}
            result = backup => panic!("backup finished early: {result:?}"),
        }
    };
    tokio::time::timeout(Duration::from_secs(60), watched)
        .await
        .expect("backup did not reach its second part");
    assert_eq!(checkpoint_states(&w).await, [(1, "writing".into())]);

    let mut w = w.restart().await;
    let cleanup = w.open(1).await;
    assert_eq!(cleanup.removed, 2);
    assert_eq!(cleanup.remaining, 0);
    assert_eq!(checkpoint_states(&w).await, [(1, "failed".into())]);
    assert!(backup_objects(&w.local_objects(), "cpb-").is_empty());
    assert!(backup_objects(&w.account_objects(account), "cpb-").is_empty());
    let staging = w.pool.dir.path().join("backup-staging");
    assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);

    // No usable checkpoint exists; the next one works.
    let result = restore_into(&w.recovery, &[w.local_source().await]).await;
    assert!(
        matches!(result, Err(BackupError::NoUsableCheckpoint { .. })),
        "{:?}",
        result.map(|r| r.2)
    );
    assert_eq!(w.backups().backup_now().await.unwrap().seq, 2);
}

/// A failure on this side (here: a part cannot be staged) ends the backup
/// at once as failed, and what it uploaded is deleted without a reopen.
#[tokio::test]
async fn a_backup_that_fails_locally_is_failed_and_cleaned_up_at_once() {
    let mut w = World::new().await;
    w.open(1).await;
    w.populate().await;
    let account = w.backup_accounts[0];
    w.configure(true, &[account]).await;
    for i in 0..100 {
        w.pool
            .ns
            .create_dir(&p(&format!("/dir-with-a-long-name-{i:04}")))
            .await
            .unwrap();
    }
    // The second part of checkpoint 1 cannot be created in staging.
    let blocker = w.pool.dir.path().join("backup-staging/part-1-1");
    std::fs::create_dir(&blocker).unwrap();
    let result = w.backups().backup_now().await;
    assert!(matches!(result, Err(BackupError::Staging(_))), "{result:?}");
    assert_eq!(checkpoint_states(&w).await, [(1, "failed".into())]);
    for dir in [w.local_objects(), w.account_objects(account)] {
        assert!(backup_objects(&dir, "cpb-").is_empty(), "{}", dir.display());
    }
    std::fs::remove_dir(&blocker).unwrap();
    assert_eq!(w.backups().backup_now().await.unwrap().seq, 2);
}

/// The checkpoint a store was restored from was recorded without its copies
/// (they come after the snapshot). Once retired, its parts are deleted.
#[tokio::test]
async fn a_restored_checkpoint_is_deleted_once_it_is_retired() {
    let mut w = World::new().await;
    w.open(256).await;
    w.populate().await;
    let account = w.backup_accounts[0];
    w.configure(true, &[account]).await;
    w.backups().set_keep_last(1).await.unwrap();
    w.backups().backup_now().await.unwrap();
    let (_dir, store, report) = restore_into(&w.recovery, &[w.local_source().await])
        .await
        .unwrap();
    assert_eq!(report.checkpoint, 1);
    let keys = Keyring::new(&store).load().await.unwrap();
    let registry = Registry::new(&store);
    let mut set = BackendSet::new();
    let disk = registry
        .open_localdisk(&registry.account(account).await.unwrap())
        .await
        .unwrap();
    set.insert(account, Arc::new(disk));
    let (b, _) = Backups::open(&store, keys, set, BackupOptions::default())
        .await
        .unwrap();
    let report = b.backup_now().await.unwrap();
    assert_eq!((report.seq, report.retired), (2, vec![1]));
    assert_eq!(report.cleanup.remaining, 0);
    for dir in [w.local_objects(), w.account_objects(account)] {
        let parts = backup_objects(&dir, "cpb-");
        assert!(parts.iter().all(|n| n.contains("-c2-")), "{parts:?}");
        assert!(!parts.is_empty());
    }
}

/// Envelopes that cannot be read are not reported as a wrong recovery key,
/// and a source that cannot be listed is named once.
#[tokio::test]
async fn unreadable_envelopes_and_sources_are_reported_as_such() {
    let mut w = World::new().await;
    w.open(256).await;
    w.populate().await;
    w.configure(true, &[]).await;
    w.backups().backup_now().await.unwrap();
    async fn faulty(w: &World) -> FaultyBackend<cloude_pool::hosts::LocalDisk> {
        let config = LocalDiskConfig::new(w.local.path());
        let disk = cloude_pool::hosts::LocalDisk::open(config).await.unwrap();
        FaultyBackend::new(disk, Arc::clone(&w.clock) as Arc<dyn Clock>)
    }

    let corrupt = faulty(&w).await;
    corrupt.faults().set_corrupt_reads(true);
    let result = restore_into(&w.recovery, &[Arc::new(corrupt) as Arc<dyn Backend>]).await;
    match result {
        Err(BackupError::EnvelopesUnreadable(sources)) => {
            assert!(!sources.is_empty());
            assert!(sources.iter().all(|(i, _)| *i == 0));
        }
        other => panic!("{:?}", other.map(|r| r.2)),
    }

    let down = faulty(&w).await;
    down.faults().set(Condition::Unavailable, None);
    let sources = [w.local_source().await, Arc::new(down) as Arc<dyn Backend>];
    let (_dir, _store, report) = restore_into(&w.recovery, &sources).await.unwrap();
    assert_eq!(
        report.unreadable_sources.len(),
        1,
        "{:?}",
        report.unreadable_sources
    );
    assert_eq!(report.unreadable_sources[0].0, 1);
}

#[tokio::test]
async fn restore_refuses_wrong_keys_missing_backups_and_existing_state() {
    let mut w = World::new().await;
    w.open(256).await;
    w.populate().await;
    w.configure(true, &[]).await;
    w.backups().backup_now().await.unwrap();

    let other = TestPool::new().await;
    let (_, other_recovery) = Keyring::new(&other.store).initialize().await.unwrap();
    let result = restore_into(&other_recovery, &[w.local_source().await]).await;
    assert!(
        matches!(result, Err(BackupError::Key(KeyError::WrongRecoveryKey))),
        "{:?}",
        result.map(|r| r.2)
    );

    let empty = tempfile::tempdir().unwrap();
    let source = open_local_backup_dir(empty.path()).await.unwrap();
    let result = restore_into(&w.recovery, &[source]).await;
    assert!(matches!(result, Err(BackupError::NoBackupFound)));

    let state = tempfile::tempdir().unwrap();
    std::fs::write(state.path().join("metadata.sqlite3"), b"existing").unwrap();
    let lock = StateLock::acquire(&Config::new(state.path()).unwrap()).unwrap();
    let result = restore(
        lock,
        ReadConnections::default(),
        &w.recovery,
        &[w.local_source().await],
    )
    .await;
    assert!(matches!(result, Err(BackupError::StateNotEmpty(_))));
    assert_eq!(
        std::fs::read(state.path().join("metadata.sqlite3")).unwrap(),
        b"existing"
    );
}

// ---------------------------------------------------------------- binary

fn run_bin(args: &[&std::ffi::OsStr], stdin: Option<&str>) -> std::process::Output {
    use std::io::Write;
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    if let Some(text) = stdin {
        input.write_all(text.as_bytes()).unwrap();
    }
    drop(input);
    child.wait_with_output().unwrap()
}

/// The recovery key is shown once. If it cannot be shown, the command must
/// be repeatable.
#[test]
fn init_keys_creates_no_keys_when_the_recovery_key_cannot_be_shown() {
    let state = tempfile::tempdir().unwrap();
    let args: [&std::ffi::OsStr; 3] = [
        "init-keys".as_ref(),
        "--state-dir".as_ref(),
        state.path().as_os_str(),
    ];
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(writer)
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("no keys were created"));

    let out = run_bin(&args, None);
    assert!(out.status.success(), "{out:?}");
    RecoveryKey::parse(String::from_utf8(out.stdout).unwrap().trim()).unwrap();
}

#[tokio::test]
async fn the_binary_initializes_keys_and_restores_from_standard_input() {
    let state = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let s = state.path().as_os_str();
    let init = |args: &[&std::ffi::OsStr]| run_bin(args, None);
    let out = init(&["init-keys".as_ref(), "--state-dir".as_ref(), s]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let recovery = RecoveryKey::parse(text.trim()).unwrap();
    assert!(!String::from_utf8_lossy(&out.stderr).contains(text.trim()));
    let again = init(&["init-keys".as_ref(), "--state-dir".as_ref(), s]);
    assert!(!again.status.success());

    // Configure and take a backup through the library.
    {
        let (store, ns) = common::open_at(state.path()).await;
        ns.create_dir(&p("/kept")).await.unwrap();
        let keys = Keyring::new(&store).load().await.unwrap();
        let (b, _) = Backups::open(&store, keys, BackendSet::new(), BackupOptions::default())
            .await
            .unwrap();
        b.set_local_dir(Some(backups.path())).await.unwrap();
        b.backup_now().await.unwrap();
        drop(b);
        store.close().await;
    }

    let target = tempfile::tempdir().unwrap();
    let args: [&std::ffi::OsStr; 5] = [
        "restore".as_ref(),
        "--state-dir".as_ref(),
        target.path().as_os_str(),
        "--from".as_ref(),
        backups.path().as_os_str(),
    ];
    let other = TestPool::new().await;
    let (_, wrong) = Keyring::new(&other.store).initialize().await.unwrap();
    let out = run_bin(&args, Some(&format!("{}\n", wrong.to_text().as_str())));
    assert!(!out.status.success());
    assert!(!target.path().join("metadata.sqlite3").exists());
    let out = run_bin(&args, Some("not a key\n"));
    assert!(!out.status.success());

    let out = run_bin(&args, Some(&format!("{}\n", recovery.to_text().as_str())));
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("restored checkpoint 1"));
    let (store, ns) = common::open_at(target.path()).await;
    assert_eq!(names(&ns, "/").await, ["kept"]);
    Keyring::new(&store).load().await.unwrap();

    let missing = target.path().join("no-such-dir");
    let out = run_bin(
        &[
            "restore".as_ref(),
            "--state-dir".as_ref(),
            tempfile::tempdir().unwrap().path().as_os_str(),
            "--from".as_ref(),
            missing.as_os_str(),
        ],
        Some(&format!("{}\n", recovery.to_text().as_str())),
    );
    assert!(!out.status.success());
    assert!(!missing.exists(), "a mistyped source is not created");
}
