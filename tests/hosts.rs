//! Host and account registry: unequal account counts, labels, distinct
//! roots, lifecycle, persistence, and database backstops.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::path::{Path, PathBuf};

use cloude_pool::hosts::{
    Account, AccountBackend, AccountId, Backend, Host, HostId, Lifecycle, Limit, LocalDiskConfig,
    Registry, RegistryError,
};
use common::{TestPool, raw_pool};

struct Topology {
    pool: TestPool,
    roots: tempfile::TempDir,
    registry: Registry,
}

impl Topology {
    async fn new() -> Self {
        let pool = TestPool::new().await;
        let registry = Registry::new(&pool.store);
        Self {
            pool,
            roots: tempfile::tempdir().unwrap(),
            registry,
        }
    }

    fn root(&self, name: &str) -> PathBuf {
        let path = self.roots.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    async fn host_with(&self, label: &str, accounts: usize) -> (Host, Vec<Account>) {
        let host = self.registry.create_host(label, "local").await.unwrap();
        let mut created = Vec::new();
        for i in 0..accounts {
            let root = self.root(&format!("{label}-{i}"));
            let mut config = LocalDiskConfig::new(root);
            config.quota_bytes = Some(1 << 30);
            created.push(
                self.registry
                    .add_localdisk_account(host.id, &format!("acct-{i}"), config)
                    .await
                    .unwrap(),
            );
        }
        (host, created)
    }

    async fn restart(self) -> Self {
        let pool = self.pool.restart().await;
        let registry = Registry::new(&pool.store);
        Self {
            pool,
            roots: self.roots,
            registry,
        }
    }
}

#[tokio::test]
async fn hosts_keep_independent_unequal_account_counts_across_restart() {
    let t = Topology::new().await;
    let counts = [5, 8, 13, 0, 1, 2, 3, 4];
    for (i, n) in counts.iter().enumerate() {
        t.host_with(&format!("host-{i}"), *n).await;
    }
    let t = t.restart().await;
    let hosts = t.registry.hosts().await.unwrap();
    assert_eq!(hosts.len(), counts.len());
    let mut all_ids = Vec::new();
    for (host, n) in hosts.iter().zip(counts) {
        let accounts = t.registry.accounts(host.id).await.unwrap();
        assert_eq!(accounts.len(), n, "{}", host.label);
        for a in &accounts {
            assert_eq!(a.host_id, host.id);
            assert_eq!(a.lifecycle, Lifecycle::Active);
            all_ids.push(a.id);
        }
    }
    let total: usize = counts.iter().sum();
    all_ids.sort();
    all_ids.dedup();
    assert_eq!(all_ids.len(), total, "account ids are unique pool-wide");
}

#[tokio::test]
async fn labels_are_unique_where_they_must_be() {
    let t = Topology::new().await;
    let (a, _) = t.host_with("Alpha", 1).await;
    let (b, _) = t.host_with("Beta", 0).await;
    assert!(matches!(
        t.registry.create_host("alpha", "other").await,
        Err(RegistryError::HostExists(_))
    ));
    // Same account label on another host is fine; on the same host it is not.
    t.registry
        .add_localdisk_account(b.id, "acct-0", LocalDiskConfig::new(t.root("b0")))
        .await
        .unwrap();
    assert!(matches!(
        t.registry
            .add_localdisk_account(a.id, "ACCT-0", LocalDiskConfig::new(t.root("a-dup")))
            .await,
        Err(RegistryError::AccountExists(..))
    ));
    for bad in ["", " padded", "tab\tbed", &"x".repeat(65)] {
        assert!(matches!(
            t.registry.create_host(bad, "local").await,
            Err(RegistryError::InvalidLabel { .. })
        ));
        assert!(matches!(
            t.registry.create_host("fine", bad).await,
            Err(RegistryError::InvalidLabel { .. })
        ));
    }
    assert_eq!(
        t.registry.hosts().await.unwrap().len(),
        2,
        "no partial inserts"
    );
}

#[tokio::test]
async fn account_roots_must_be_distinct_existing_directories_outside_the_state() {
    let t = Topology::new().await;
    let (host, accounts) = t.host_with("h", 1).await;
    let AccountBackend::LocalDisk(first) = &accounts[0].backend else {
        panic!("not localdisk")
    };
    let first_root = first.root.clone();
    let add = |root: PathBuf, label: &'static str| {
        let registry = t.registry.clone();
        async move {
            registry
                .add_localdisk_account(host.id, label, LocalDiskConfig::new(root))
                .await
        }
    };

    let nested = first_root.join("inner");
    std::fs::create_dir(&nested).unwrap();
    let file = t.roots.path().join("plain-file");
    std::fs::write(&file, b"x").unwrap();
    let state_child = t.pool.dir.path().join("accounts");
    std::fs::create_dir(&state_child).unwrap();

    let cases: Vec<(PathBuf, &str)> = vec![
        (PathBuf::from("relative/root"), "invalid"),
        (t.roots.path().join("missing"), "invalid"),
        (file, "invalid"),
        (state_child, "invalid"),
        (t.pool.dir.path().to_path_buf(), "invalid"),
        (first_root.clone(), "overlap"),
        (first_root.join("inner/.."), "overlap"),
        (nested, "overlap"),
        (t.roots.path().to_path_buf(), "overlap"),
    ];
    for (i, (root, expect)) in cases.into_iter().enumerate() {
        let label = ["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8"][i];
        let result = add(root.clone(), label).await;
        let ok = match expect {
            "invalid" => matches!(result, Err(RegistryError::InvalidRoot { .. })),
            _ => {
                matches!(result, Err(RegistryError::RootOverlaps { other, .. }) if other == accounts[0].id)
            }
        };
        assert!(ok, "{}: {result:?}", root.display());
    }
    assert_eq!(t.registry.accounts(host.id).await.unwrap().len(), 1);

    // A sibling directory is fine and is stored canonically.
    let sibling = add(t.root("sibling").join("."), "ok").await.unwrap();
    let AccountBackend::LocalDisk(config) = &sibling.backend else {
        panic!("not localdisk")
    };
    assert_eq!(config.root, t.root("sibling").canonicalize().unwrap());
}

#[tokio::test]
async fn missing_hosts_and_accounts_are_reported() {
    let t = Topology::new().await;
    let (host, accounts) = t.host_with("h", 1).await;
    let missing_host = HostId::new(host.id.get() + 1);
    let missing_account = AccountId::new(accounts[0].id.get() + 1);
    assert!(matches!(
        t.registry.host(missing_host).await,
        Err(RegistryError::HostNotFound(id)) if id == missing_host
    ));
    assert!(matches!(
        t.registry.accounts(missing_host).await,
        Err(RegistryError::HostNotFound(_))
    ));
    assert!(matches!(
        t.registry.account(missing_account).await,
        Err(RegistryError::AccountNotFound(id)) if id == missing_account
    ));
    assert!(matches!(
        t.registry.set_account_enabled(missing_account, false).await,
        Err(RegistryError::AccountNotFound(_))
    ));
    assert!(matches!(
        t.registry
            .add_localdisk_account(missing_host, "x", LocalDiskConfig::new(t.root("x")))
            .await,
        Err(RegistryError::HostNotFound(_))
    ));
    assert_eq!(t.registry.host(host.id).await.unwrap(), host);
    assert_eq!(
        t.registry.account(accounts[0].id).await.unwrap(),
        accounts[0]
    );
}

#[tokio::test]
async fn only_active_and_disabled_toggle_and_removed_is_final() {
    let t = Topology::new().await;
    let (_, accounts) = t.host_with("h", 2).await;
    let id = accounts[0].id;
    let disabled = t.registry.set_account_enabled(id, false).await.unwrap();
    assert_eq!(disabled.lifecycle, Lifecycle::Disabled);
    let t = t.restart().await;
    assert_eq!(
        t.registry.account(id).await.unwrap().lifecycle,
        Lifecycle::Disabled
    );
    assert_eq!(
        t.registry
            .set_account_enabled(id, true)
            .await
            .unwrap()
            .lifecycle,
        Lifecycle::Active
    );

    // Draining/removal are not exposed yet; set them directly to check that
    // the service refuses to toggle them and the database keeps removal final.
    let other = accounts[1].id;
    let pool = raw_pool(&t.pool.dir.path().join("metadata.sqlite3")).await;
    for state in ["draining", "declared_lost", "removed"] {
        sqlx::query("UPDATE accounts SET lifecycle = ? WHERE id = ?")
            .bind(state)
            .bind(other.get())
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            t.registry.set_account_enabled(other, true).await,
            Err(RegistryError::InvalidTransition { .. })
        ));
    }
    assert!(
        sqlx::query("UPDATE accounts SET lifecycle = 'active' WHERE id = ?")
            .bind(other.get())
            .execute(&pool)
            .await
            .is_err(),
        "removed is final"
    );
    pool.close().await;
}

#[tokio::test]
async fn database_backstops_protect_registry_identity() {
    let t = Topology::new().await;
    let (_, accounts) = t.host_with("h", 2).await;
    let pool = raw_pool(&t.pool.dir.path().join("metadata.sqlite3")).await;
    let id = accounts[0].id.get();
    for sql in [
        "DELETE FROM accounts WHERE id = ?1",
        "DELETE FROM hosts",
        "UPDATE accounts SET host_id = host_id + 100 WHERE id = ?1",
        "UPDATE accounts SET localdisk_root = '/elsewhere' WHERE id = ?1",
        "UPDATE accounts SET backend = 'other' WHERE id = ?1",
        "UPDATE accounts SET lifecycle = 'gone' WHERE id = ?1",
        "UPDATE accounts SET localdisk_quota_bytes = -1 WHERE id = ?1",
        "UPDATE accounts SET localdisk_root = (SELECT localdisk_root FROM accounts WHERE id <> ?1)",
        "INSERT INTO accounts (host_id, label, label_key, backend, created_at_ms) \
         VALUES (1, 'x', 'x', 'localdisk', 0)",
    ] {
        assert!(
            sqlx::query(sql).bind(id).execute(&pool).await.is_err(),
            "{sql}"
        );
    }
    pool.close().await;
}

#[tokio::test]
async fn registered_localdisk_accounts_open_with_their_limits() {
    let t = Topology::new().await;
    let host = t.registry.create_host("h", "local").await.unwrap();
    let mut config = LocalDiskConfig::new(t.root("limited"));
    config.quota_bytes = Some(1000);
    config.max_objects = Some(3);
    config.max_object_bytes = Some(400);
    let account = t
        .registry
        .add_localdisk_account(host.id, "limited", config)
        .await
        .unwrap();
    let unknown = t
        .registry
        .add_localdisk_account(host.id, "unknown", LocalDiskConfig::new(t.root("unknown")))
        .await
        .unwrap();
    let t = t.restart().await;

    let disk = t
        .registry
        .open_localdisk(&t.registry.account(account.id).await.unwrap())
        .await
        .unwrap();
    disk.check().await.unwrap();
    let quota = disk.quota().await.unwrap();
    assert_eq!(quota.bytes.limit, Limit::Finite(1000));
    assert_eq!(quota.objects.limit, Limit::Finite(3));
    assert_eq!(disk.capabilities().max_object_bytes, Limit::Finite(400));

    let open = t
        .registry
        .open_localdisk(&t.registry.account(unknown.id).await.unwrap())
        .await
        .unwrap();
    let quota = open.quota().await.unwrap();
    assert_eq!(quota.bytes.limit, Limit::Unknown, "never unlimited");
    assert_eq!(open.capabilities().max_object_bytes, Limit::Unknown);

    assert!(matches!(
        t.registry
            .add_localdisk_account(host.id, "zero", {
                let mut c = LocalDiskConfig::new(t.root("zero"));
                c.max_object_bytes = Some(0);
                c
            })
            .await,
        Err(RegistryError::InvalidLimit(0))
    ));
    assert!(matches!(
        t.registry
            .add_localdisk_account(host.id, "huge", {
                let mut c = LocalDiskConfig::new(t.root("huge"));
                c.quota_bytes = Some(u64::MAX);
                c
            })
            .await,
        Err(RegistryError::InvalidLimit(_))
    ));
}

// ------------------------------------------------- add-local-account (CLI)

fn add_account(state: &Path, host: &str, account: &str, root: &Path) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .arg("add-local-account")
        .arg("--state-dir")
        .arg(state)
        .args(["--host", host, "--account", account, "--root"])
        .arg(root)
        .args(["--quota-bytes", "1073741824"])
        .output()
        .unwrap()
}

/// The command a person uses to try the server with local folders: it
/// creates the host on first use, adds accounts that placement can use, and
/// refuses what the registry refuses.
#[tokio::test]
async fn add_local_account_sets_up_hosts_that_store_files() {
    let state = tempfile::tempdir().unwrap();
    let roots = tempfile::tempdir().unwrap();
    for i in 0..5 {
        let root = roots.path().join(format!("a{i}"));
        std::fs::create_dir(&root).unwrap();
        let out = add_account(state.path(), "home", &format!("a{i}"), &root);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout).unwrap();
        let first = if i == 0 { "new" } else { "existing" };
        assert!(
            text.starts_with(&format!("host \"home\" ({first}): added account \"a{i}\"")),
            "{text}"
        );
        assert_eq!(text.contains("stores files once"), i < 4, "{text}");
        assert_eq!(text.contains("confirm the offer"), i == 0, "{text}");
    }
    // Refused: the same label again, a root inside the state directory, a
    // missing root. Nothing is added.
    let again = add_account(state.path(), "home", "a0", &roots.path().join("a0"));
    let inside = state.path().join("inside");
    std::fs::create_dir(&inside).unwrap();
    let overlapping = add_account(state.path(), "home", "x", &inside);
    let missing = add_account(state.path(), "home", "y", &roots.path().join("none"));
    for out in [again, overlapping, missing] {
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("error: "));
    }

    // The accounts are what `serve` opens, and a file can be stored on them.
    let (store, ns) = common::open_at(state.path()).await;
    let registry = Registry::new(&store);
    let hosts = registry.hosts().await.unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(registry.accounts(hosts[0].id).await.unwrap().len(), 5);
    let backends = cloude_pool::storage::pool::BackendSet::open_localdisk(&registry)
        .await
        .unwrap();
    let keys = cloude_pool::storage::pool::PoolKeys::new(
        cloude_pool::storage::format::KeyId::new(1),
        cloude_pool::storage::format::DataKey::from_bytes([3; 32]),
    );
    let (pool, _) = cloude_pool::storage::pool::Pool::open(
        &store,
        keys,
        backends,
        cloude_pool::storage::pool::PoolOptions::default(),
    )
    .await
    .unwrap();
    let data = vec![9u8; 300_000];
    let staged = pool
        .write(&[hosts[0].id], data.len() as u64, &mut data.as_slice())
        .await
        .unwrap();
    pool.commit(
        staged.version,
        &common::p("/f"),
        cloude_pool::namespace::CommitPrecondition::Any,
    )
    .await
    .unwrap();
    assert_eq!(
        ns.stat(&common::p("/f")).await.unwrap().size_bytes,
        Some(300_000)
    );
}
