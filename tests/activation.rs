//! Accounts opened, changed, and reopened while the daemon runs (M6-2, ADR
//! 0014 section 3): operations keep the backend they started with.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use cloude_pool::hosts::{
    AccountId, BackendError, HostId, LocalDiskConfig, ObjectName, Registry, RegistryError,
};
use cloude_pool::namespace::CommitPrecondition;
use cloude_pool::plugins::{AccountConfig, PluginSet, Settings};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{
    AccountUnavailable, BackendSet, Pool, PoolError, PoolKeys, PoolOptions, ReconfigureError,
};
use common::plugin::FOLDER;
use common::{TestPool, data, p, target_host};
use tokio::io::AsyncWriteExt;

struct Live {
    t: TestPool,
    roots: tempfile::TempDir,
    registry: Registry,
    host: HostId,
    pool: Pool,
}

fn plugins() -> PluginSet {
    let mut set = PluginSet::builtin();
    set.add(&FOLDER);
    set
}

impl Live {
    /// A running pool whose one host has no account yet.
    async fn new() -> Self {
        let t = TestPool::new().await;
        let registry = Registry::new(&t.store);
        let host = target_host(&t.store, "h").await.id;
        let set = BackendSet::open(&registry, &plugins()).await.unwrap();
        let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
        let (pool, _) = Pool::open(&t.store, keys, set, PoolOptions::default())
            .await
            .unwrap();
        Self {
            t,
            roots: tempfile::tempdir().unwrap(),
            registry,
            host,
            pool,
        }
    }

    fn set(&self) -> &BackendSet {
        self.pool.backends()
    }

    fn folder(&self, label: &str) -> String {
        let root = self.roots.path().join(label);
        std::fs::create_dir_all(&root).unwrap();
        root.to_str().unwrap().to_owned()
    }

    /// Adds an account of the test plugin to the running pool.
    async fn add(&self, label: &str) -> AccountId {
        let config = AccountConfig::new()
            .with("root", self.folder(label))
            .with("quota_bytes", (1u64 << 30).to_string())
            .with("max_objects", "1000")
            .with("max_object_bytes", (64u64 << 20).to_string());
        self.registry
            .add_plugin_account(self.host, label, &FOLDER, &config)
            .await
            .unwrap()
            .id
    }

    async fn activate(&self, id: AccountId) -> Result<(), AccountUnavailable> {
        self.set()
            .activate(&self.registry, &plugins(), id)
            .await
            .unwrap()
    }

    /// The owner's check: records what the account can hold.
    async fn check(&self, id: AccountId) {
        let backend = self.set().get(id).unwrap();
        CapacityLedger::new(&self.t.store)
            .record(id, &backend.quota().await.unwrap(), &backend.capabilities())
            .await
            .unwrap();
    }
}

fn settings(max_object_bytes: &str) -> Settings {
    Settings::new()
        .with("quota_bytes", (1u64 << 30).to_string())
        .with("max_objects", "1000")
        .with("max_object_bytes", max_object_bytes)
}

fn name(n: &str) -> ObjectName {
    ObjectName::new(n).unwrap()
}

#[tokio::test]
async fn accounts_added_while_running_take_data_without_a_restart() {
    let live = Live::new().await;
    let bytes = data(1000, 1);
    let before = live.pool.write(&[live.host], 1000, &mut &bytes[..]).await;
    assert!(matches!(before, Err(PoolError::NoHostPlaced { .. })));
    // The backups hold a clone; it sees the same accounts.
    let clone = live.set().clone();
    for label in ["a", "b", "c"] {
        let id = live.add(label).await;
        assert!(live.set().get(id).is_none());
        live.activate(id).await.unwrap();
        live.check(id).await;
        assert!(clone.get(id).is_some());
    }
    let staged = live
        .pool
        .write(&[live.host], 1000, &mut &bytes[..])
        .await
        .unwrap();
    live.pool
        .commit(staged.version, &p("/f"), CommitPrecondition::Any)
        .await
        .unwrap();
    let mut out = Vec::new();
    live.pool
        .read_path(&p("/f"), 0..1000, &mut out)
        .await
        .unwrap();
    assert_eq!(out, bytes);
}

#[tokio::test]
async fn running_operations_finish_on_the_backend_they_started_with() {
    let live = Live::new().await;
    let id = live.add("a").await;
    live.activate(id).await.unwrap();
    let old = live.set().get(id).unwrap();
    let object = name("x");
    // A put that has sent half of its body, and a get waiting for its sink.
    let (mut to_put, mut body) = tokio::io::duplex(64);
    let put = old.put(&object, 200, &mut body);
    let change = async {
        to_put.write_all(&[1; 100]).await.unwrap();
        // From now on objects have at most 10 bytes.
        live.set()
            .reconfigure(&live.registry, &plugins(), id, &settings("10"))
            .await
            .unwrap();
        to_put.write_all(&[2; 100]).await.unwrap();
        drop(to_put);
    };
    let (stored, ()) = tokio::join!(put, change);
    assert_eq!(stored.unwrap().len, 200);
    let new = live.set().get(id).unwrap();
    assert!(!Arc::ptr_eq(&old, &new));
    let refused = new.put(&name("y"), 11, &mut &[0u8; 11][..]).await;
    assert!(
        matches!(refused, Err(BackendError::ObjectTooLarge { .. })),
        "{refused:?}"
    );
    // Same storage: the new backend reads what the old one wrote.
    let mut out = Vec::new();
    new.get(&object, 0..200, &mut out).await.unwrap();
    assert_eq!(out, [[1u8; 100], [2u8; 100]].concat());
}

#[tokio::test]
async fn settings_that_do_not_open_change_nothing() {
    let live = Live::new().await;
    let id = live.add("a").await;
    live.activate(id).await.unwrap();
    let old = live.set().get(id).unwrap();
    let stored = live.registry.account(id).await.unwrap();
    let refused = live
        .set()
        .reconfigure(&live.registry, &plugins(), id, &settings("many"))
        .await;
    assert!(
        matches!(refused, Err(ReconfigureError::Refused(_))),
        "{refused:?}"
    );
    assert!(Arc::ptr_eq(&old, &live.set().get(id).unwrap()));
    assert_eq!(live.registry.account(id).await.unwrap(), stored);
    // Stored settings are the ones the next start uses.
    live.set()
        .reconfigure(&live.registry, &plugins(), id, &settings("10"))
        .await
        .unwrap();
    let set = BackendSet::open(&live.registry, &plugins()).await.unwrap();
    let limit = set.get(id).unwrap().capabilities().max_object_bytes;
    assert_eq!(limit, cloude_pool::hosts::Limit::Finite(10));
}

#[tokio::test]
async fn localdisk_settings_change_too_but_never_the_root() {
    let live = Live::new().await;
    let config = LocalDiskConfig::new(live.folder("disk"));
    let id = live
        .registry
        .add_localdisk_account(live.host, "disk", config)
        .await
        .unwrap()
        .id;
    let before = live.registry.account(id).await.unwrap().backend;
    live.activate(id).await.unwrap();
    live.set()
        .reconfigure(&live.registry, &plugins(), id, &settings("10"))
        .await
        .unwrap();
    let after = live.registry.account(id).await.unwrap().backend;
    let parts = |b: &cloude_pool::hosts::AccountBackend| match b {
        cloude_pool::hosts::AccountBackend::LocalDisk(c) => (c.root.clone(), c.max_object_bytes),
        other => panic!("{other:?}"),
    };
    assert_eq!(parts(&before).0, parts(&after).0);
    assert_eq!((parts(&before).1, parts(&after).1), (None, Some(10)));
}

#[tokio::test]
async fn accounts_that_failed_to_open_are_tried_again_but_plugins_need_a_restart() {
    let live = Live::new().await;
    let id = live.add("a").await;
    let root = live.roots.path().join("a");
    std::fs::remove_dir(&root).unwrap();
    let failed = live.activate(id).await;
    assert!(matches!(failed, Err(AccountUnavailable::OpenFailed(_))));
    let again = live.set().reopen_failed(&live.registry, &plugins()).await;
    assert!(again.unwrap().is_empty());
    std::fs::create_dir(&root).unwrap();
    let again = live.set().reopen_failed(&live.registry, &plugins()).await;
    assert_eq!(again.unwrap(), [id]);
    assert!(live.set().get(id).is_some() && live.set().unavailable().is_empty());

    let other = live.add("b").await;
    let without = PluginSet::builtin();
    let missing = live.set().activate(&live.registry, &without, other).await;
    assert!(matches!(
        missing,
        Ok(Err(AccountUnavailable::PluginMissing(_)))
    ));
    let again = live.set().reopen_failed(&live.registry, &plugins()).await;
    assert!(again.unwrap().is_empty(), "a missing plugin is not retried");

    let none = live
        .set()
        .activate(&live.registry, &without, AccountId::new(99))
        .await;
    assert!(matches!(none, Err(RegistryError::AccountNotFound(_))));
}
