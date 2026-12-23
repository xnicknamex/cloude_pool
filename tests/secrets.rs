//! Provider credentials (M6-3, ADR 0014 section 4) with a synthetic
//! provider whose tokens rotate: encrypted storage, generations, crashes
//! around a rotation, logging in again, and backup and restore.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::path::Path;
use std::sync::Arc;

use cloude_pool::audit::AuditLog;
use cloude_pool::backup::{BackupOptions, Backups, open_local_backup_dir, restore};
use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::hosts::{AccountId, BackendError, HostId, Registry, RegistryError};
use cloude_pool::keys::{Keyring, RecoveryKey};
use cloude_pool::metadata::MetadataStore;
use cloude_pool::namespace::CommitPrecondition;
use cloude_pool::plugins::{AccountConfig, CredentialError, CredentialStore, PluginSet, Secret};
use cloude_pool::secrets::SecretVault;
use cloude_pool::state::LOCK_FILE_NAME;
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions, ReconfigureError};
use common::plugin::TOKEN;
use common::schema::run;
use common::{data, metadata_path, open_at, p, raw_pool, target_host};

struct Site {
    state: tempfile::TempDir,
    roots: tempfile::TempDir,
    store: MetadataStore,
    keys: PoolKeys,
    recovery: RecoveryKey,
    registry: Registry,
    host: HostId,
}

fn plugins() -> PluginSet {
    let mut set = PluginSet::builtin();
    set.add(&TOKEN);
    set
}

async fn registry(store: &MetadataStore, keys: &PoolKeys) -> Registry {
    let vault = SecretVault::open(store, keys).await.unwrap();
    Registry::new(store).with_secrets(Arc::new(vault))
}

impl Site {
    async fn new() -> Self {
        let state = tempfile::tempdir().unwrap();
        let (store, _) = open_at(state.path()).await;
        let (keys, recovery) = Keyring::new(&store).initialize().await.unwrap();
        let registry = registry(&store, &keys).await;
        let host = target_host(&store, "h").await.id;
        Self {
            state,
            roots: tempfile::tempdir().unwrap(),
            store,
            keys,
            recovery,
            registry,
            host,
        }
    }

    /// A new process on the same state directory.
    async fn restart(mut self) -> Self {
        self.store.close().await;
        (self.store, _) = open_at(self.state.path()).await;
        self.registry = registry(&self.store, &self.keys).await;
        self
    }

    fn file(&self, account: &str, name: &str) -> std::path::PathBuf {
        self.roots.path().join(account).join(name)
    }

    /// An account `<name>` whose provider accepts `<name>:s3cret`.
    async fn add(&self, name: &str) -> AccountId {
        std::fs::create_dir_all(self.roots.path().join(name)).unwrap();
        let token = format!("{name}:s3cret");
        std::fs::write(self.file(name, "valid"), &token).unwrap();
        let config = AccountConfig::new()
            .with("root", self.roots.path().join(name).to_str().unwrap())
            .with_secret("token", Secret::new(token));
        self.registry
            .add_account(self.host, name, &TOKEN, &config)
            .await
            .unwrap()
            .id
    }

    async fn open(&self) -> BackendSet {
        BackendSet::open(&self.registry, &plugins()).await.unwrap()
    }

    fn handle(&self, id: AccountId) -> Arc<dyn CredentialStore> {
        self.registry.secrets().unwrap().handle(id)
    }

    async fn token(&self, id: AccountId) -> (String, u64) {
        let c = self.handle(id).current().await.unwrap().unwrap();
        (c.secret.expose().to_owned(), c.generation)
    }

    async fn login(
        &self,
        set: &BackendSet,
        id: AccountId,
        token: &str,
    ) -> Result<(), ReconfigureError> {
        set.reauthenticate(&self.registry, &plugins(), id, Secret::new(token))
            .await
    }

    async fn sql(&self, sql: &str) -> Result<(), sqlx::Error> {
        let raw = raw_pool(&metadata_path(self.state.path())).await;
        let result = run(&raw, sql).await;
        raw.close().await;
        result.map(|_| ())
    }
}

/// Whether any file under `dir` contains `needle`. Windows refuses to read
/// the state lock and SQLite's lock index while they are in use; neither
/// holds content.
fn found(dir: &Path, needle: &str) -> bool {
    std::fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        let locks = path.ends_with(LOCK_FILE_NAME)
            || path
                .extension()
                .is_some_and(|e| e.to_string_lossy().ends_with("-shm"));
        if path.is_dir() {
            found(&path, needle)
        } else if locks {
            false
        } else {
            let bytes = std::fs::read(&path).unwrap();
            bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
        }
    })
}

#[tokio::test]
async fn only_the_current_generation_is_replaced() {
    let site = Site::new().await;
    let (a, b) = (site.add("a").await, site.add("b").await);
    let handle = site.handle(a);
    assert_eq!(site.token(a).await, ("a:s3cret".to_owned(), 1));
    assert_eq!(handle.replace(Secret::new("a:2"), 1).await, Ok(2));
    for stale in [0, 1, 3, u64::MAX] {
        let refused = handle.replace(Secret::new("a:x"), stale).await;
        assert_eq!(refused, Err(CredentialError::Stale), "{stale}");
    }
    assert_eq!(site.token(a).await, ("a:2".to_owned(), 2));
    assert_eq!(
        site.token(b).await,
        ("b:s3cret".to_owned(), 1),
        "its own only"
    );
    // The owner's login wins over a refresh that read the one before it.
    let set = site.open().await;
    std::fs::write(site.file("a", "valid"), "a:owner").unwrap();
    site.login(&set, a, "a:owner").await.unwrap();
    let late = handle.replace(Secret::new("a:late"), 2).await;
    assert_eq!(late, Err(CredentialError::Stale));
    assert_eq!(site.token(a).await, ("a:owner".to_owned(), 3));
}

#[tokio::test]
async fn credentials_are_encrypted_and_bound_to_account_and_generation() {
    let site = Site::new().await;
    let (a, b) = (site.add("a").await, site.add("b").await);
    let debug = format!("{:?} {:?}", site.registry, site.handle(a).current().await);
    assert!(!debug.contains("s3cret"), "{debug}");
    assert!(!found(site.state.path(), "s3cret"));
    let unreadable = async |id| {
        let error = site.handle(id).current().await.unwrap_err();
        assert!(!error.to_string().contains("s3cret"));
        matches!(error, CredentialError::Storage(_))
    };
    // Another account's row of the same generation; its own row under
    // another generation.
    site.handle(a)
        .replace(Secret::new("a:s3cret"), 1)
        .await
        .unwrap();
    site.sql(
        "UPDATE account_secrets SET generation = 2, \
         nonce = (SELECT nonce FROM account_secrets WHERE account_id = 1), \
         ciphertext = (SELECT ciphertext FROM account_secrets WHERE account_id = 1) \
         WHERE account_id = 2",
    )
    .await
    .unwrap();
    assert!(unreadable(b).await);
    site.sql("UPDATE account_secrets SET generation = 5 WHERE account_id = 1")
        .await
        .unwrap();
    assert!(unreadable(a).await);
    let back = site
        .sql("UPDATE account_secrets SET generation = 4 WHERE account_id = 1")
        .await;
    assert!(back.is_err(), "generations only rise");
    // An unreadable credential is no absence: the account is opened, and
    // logging in again repairs it.
    let set = site.open().await;
    assert!(set.unavailable().is_empty());
    let asked = set.get(a).unwrap().check().await;
    assert!(matches!(asked, Err(BackendError::Unavailable)), "{asked:?}");
    site.login(&set, a, "a:s3cret").await.unwrap();
    set.get(a).unwrap().check().await.unwrap();

    // Without the data key there is nowhere to put one.
    let nowhere = site.state.path().join("nowhere");
    let config = AccountConfig::new()
        .with("root", nowhere.to_str().unwrap())
        .with_secret("token", Secret::new("c:s3cret"));
    let refused = Registry::new(&site.store)
        .add_account(site.host, "c", &TOKEN, &config)
        .await;
    assert!(matches!(refused, Err(RegistryError::NoDataKey)));
    assert_eq!(site.registry.accounts(site.host).await.unwrap().len(), 2);
}

/// Gate: the crash window of a rotating token costs a login, never data.
#[tokio::test]
async fn a_token_lost_in_a_crash_needs_a_login_and_repairs_nothing() {
    let site = Site::new().await;
    let mut ids = Vec::new();
    for name in ["a", "b", "c", "d", "e"] {
        ids.push(site.add(name).await);
    }
    let set = site.open().await;
    let ledger = CapacityLedger::new(&site.store);
    for &id in &ids {
        let backend = set.get(id).unwrap();
        site.registry
            .confirm_provider_account(id, backend.as_ref())
            .await
            .unwrap();
        ledger
            .record(id, &backend.quota().await.unwrap(), &backend.capabilities())
            .await
            .unwrap();
    }
    // From now on each use of the first account's token replaces it.
    std::fs::write(site.file("a", "rotate"), "").unwrap();
    let (pool, _) = Pool::open(&site.store, site.keys.clone(), set, PoolOptions::default())
        .await
        .unwrap();
    let bytes = data(1_500_000, 3);
    let staged = pool
        .write(&[site.host], 1_500_000, &mut bytes.as_slice())
        .await
        .unwrap();
    pool.commit(staged.version, &p("/f"), CommitPrecondition::Any)
        .await
        .unwrap();
    let (_, generation) = site.token(ids[0]).await;
    assert!(generation > 1, "rotated and stored");

    // The provider rotates, and the daemon dies before it stores the token.
    std::fs::write(site.file("a", "lose"), "").unwrap();
    assert!(pool.backends().get(ids[0]).unwrap().check().await.is_err());
    std::fs::remove_file(site.file("a", "lose")).unwrap();
    std::fs::remove_file(site.file("a", "rotate")).unwrap();
    drop(pool);
    let site = site.restart().await;
    let set = site.open().await;
    let (pool, report) = Pool::open(&site.store, site.keys.clone(), set, PoolOptions::default())
        .await
        .unwrap();
    assert_eq!(report.cleanup.removed, 0);
    let set = pool.backends();
    let expired = set.get(ids[0]).unwrap().check().await;
    assert!(
        matches!(expired, Err(BackendError::AuthExpired)),
        "{expired:?}"
    );
    let read = async || {
        let mut out = Vec::new();
        pool.read_path(&p("/f"), 0..1_500_000, &mut out)
            .await
            .unwrap();
        out
    };
    assert_eq!(read().await, bytes);
    let raw = raw_pool(&metadata_path(site.state.path())).await;
    let lost: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM shard_objects WHERE state <> 'stored') + \
         (SELECT count(*) FROM mirror_jobs)",
    )
    .fetch_one(&raw)
    .await
    .unwrap();
    raw.close().await;
    assert_eq!(lost, 0, "no shard given up, no job");

    // The owner logs in; the old token's successor is not needed.
    std::fs::write(site.file("a", "valid"), "a:again").unwrap();
    site.login(set, ids[0], "a:again").await.unwrap();
    set.get(ids[0]).unwrap().check().await.unwrap();
    assert_eq!(read().await, bytes);
}

/// Gate: a credential cannot redirect an account; nothing of it is kept.
#[tokio::test]
async fn a_credential_of_another_provider_account_is_refused() {
    let site = Site::new().await;
    let (a, b) = (site.add("a").await, site.add("b").await);
    let set = site.open().await;
    let backend = set.get(a).unwrap();
    site.registry
        .confirm_provider_account(a, backend.as_ref())
        .await
        .unwrap();
    std::fs::write(site.file("a", "valid"), "b:s3cret\na:s3cret").unwrap();
    // The plugin was opened before the confirmation and does not know the
    // account; the core compares too.
    let refused = site.login(&set, a, "b:s3cret").await.unwrap_err();
    assert!(
        matches!(
            refused,
            ReconfigureError::Registry(RegistryError::Backend(BackendError::IdentityMismatch))
        ),
        "{refused:?}"
    );
    // Not confirmed yet, but the provider account of another pool account.
    std::fs::write(site.file("b", "valid"), "a:s3cret\nb:s3cret").unwrap();
    let refused = site.login(&set, b, "a:s3cret").await.unwrap_err();
    assert!(
        matches!(refused, ReconfigureError::Registry(RegistryError::ProviderAccountInUse { other }) if other == a),
        "{refused:?}"
    );
    assert_eq!(site.token(a).await, ("a:s3cret".to_owned(), 1));
    assert_eq!(site.token(b).await, ("b:s3cret".to_owned(), 1));
    assert!(Arc::ptr_eq(&backend, &set.get(a).unwrap()), "still in use");
    // A login confirms the provider account it reached, and later
    // operations use a backend that knows it.
    let before = set.get(b).unwrap();
    site.login(&set, b, "b:s3cret").await.unwrap();
    assert!(!Arc::ptr_eq(&before, &set.get(b).unwrap()));
    let refused = site.login(&set, b, "a:s3cret").await;
    assert!(refused.is_err());
    // A rotation while the credential was tried is what gets stored.
    std::fs::write(site.file("b", "rotate"), "").unwrap();
    site.login(&set, b, "b:s3cret").await.unwrap();
    assert_eq!(site.token(b).await, ("b:s3cret+".to_owned(), 3));
    // The audit log has the two logins that were accepted, no refused one,
    // and nothing of a credential.
    let log = AuditLog::new(&site.store).entries(None, 100).await.unwrap();
    let logins: Vec<&str> = log
        .iter()
        .filter(|e| e.action == "account credential replaced")
        .map(|e| e.subject.as_str())
        .collect();
    assert_eq!(logins.len(), 2, "{log:?}");
    assert!(logins.iter().all(|s| s.ends_with(" / b")), "{logins:?}");
    assert!(!format!("{log:?}").contains("s3cret"));
}

#[tokio::test]
async fn a_token_that_cannot_be_stored_keeps_working_and_is_reported() {
    let site = Site::new().await;
    let a = site.add("a").await;
    let set = site.open().await;
    let vault = Arc::clone(site.registry.secrets().unwrap());
    site.sql(
        "CREATE TRIGGER no_room BEFORE UPDATE ON account_secrets \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .await
    .unwrap();
    std::fs::write(site.file("a", "rotate"), "").unwrap();
    let backend = set.get(a).unwrap();
    backend.check().await.unwrap();
    backend.check().await.unwrap();
    assert!(vault.is_undurable(a));
    assert_eq!(site.token(a).await.0, "a:s3cret");
    site.sql("DROP TRIGGER no_room").await.unwrap();
    backend.check().await.unwrap();
    assert!(!vault.is_undurable(a));
    assert_eq!(site.token(a).await, ("a:s3cret+++".to_owned(), 2));
}

#[tokio::test]
async fn credentials_survive_backup_and_restore() {
    let site = Site::new().await;
    let a = site.add("a").await;
    site.handle(a)
        .replace(Secret::new("a:2nd-s3cret"), 1)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (backups, _) = Backups::open(
        &site.store,
        site.keys.clone(),
        BackendSet::new(),
        BackupOptions::default(),
    )
    .await
    .unwrap();
    backups.set_local_dir(Some(dir.path())).await.unwrap();
    backups.backup_now().await.unwrap();
    assert!(!found(dir.path(), "s3cret"));

    let clean = tempfile::tempdir().unwrap();
    let config = Config::new(clean.path()).unwrap();
    let source = open_local_backup_dir(dir.path()).await.unwrap();
    let (store, _) = restore(
        common::acquire(&config).await,
        ReadConnections::default(),
        &site.recovery,
        &[source],
    )
    .await
    .unwrap();
    let keys = Keyring::new(&store).load().await.unwrap();
    let restored = registry(&store, &keys).await;
    let credential = restored.secrets().unwrap().handle(a).current().await;
    let credential = credential.unwrap().unwrap();
    assert_eq!(credential.secret.expose(), "a:2nd-s3cret");
    assert_eq!(credential.generation, 2);
}
