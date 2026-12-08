//! Durable per-host placement: reservations, independence of hosts,
//! overcommit prevention under concurrency, and atomicity.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::HashSet;
use std::sync::Arc;

use cloude_pool::hosts::{
    Account, AccountId, Backend, Capabilities, Host, Limit, LocalDiskConfig, Quota, Registry, Usage,
};
use cloude_pool::namespace::{CommitPrecondition, FileVersionId};
use cloude_pool::storage::format::{KeyId, PoolId, Profile, VersionIdentity, VersionSalt};
use cloude_pool::storage::placement::{
    Blocked, CapacityLedger, HostPlan, Ineligible, PlacementError, PlacementPolicy, Purpose,
};
use common::{TestPool, p, raw_pool};

const MIB: u64 = 1 << 20;

struct World {
    pool: TestPool,
    roots: tempfile::TempDir,
    registry: Registry,
    ledger: CapacityLedger,
}

impl World {
    async fn new() -> Self {
        let pool = TestPool::new().await;
        Self {
            registry: Registry::new(&pool.store),
            ledger: CapacityLedger::new(&pool.store),
            pool,
            roots: tempfile::tempdir().unwrap(),
        }
    }

    async fn restart(self) -> Self {
        let pool = self.pool.restart().await;
        Self {
            registry: Registry::new(&pool.store),
            ledger: CapacityLedger::new(&pool.store),
            pool,
            roots: self.roots,
        }
    }

    /// A host whose accounts all report `bytes` of finite quota.
    async fn host(&self, label: &str, accounts: usize, bytes: u64) -> (Host, Vec<Account>) {
        let host = self.registry.create_host(label, "local").await.unwrap();
        let mut created = Vec::new();
        for i in 0..accounts {
            let root = self.roots.path().join(format!("{label}-{i}"));
            std::fs::create_dir_all(&root).unwrap();
            let account = self
                .registry
                .add_localdisk_account(host.id, &format!("a{i}"), LocalDiskConfig::new(root))
                .await
                .unwrap();
            self.observe(account.id, bytes).await;
            created.push(account);
        }
        (host, created)
    }

    async fn observe(&self, account: AccountId, bytes: u64) {
        let quota = Quota {
            bytes: Usage {
                used: 0,
                limit: Limit::Finite(bytes),
            },
            objects: Usage {
                used: 0,
                limit: Limit::Unlimited,
            },
        };
        let caps = Capabilities {
            max_object_bytes: Limit::Finite(64 * MIB),
            consistent_listing: true,
        };
        self.ledger.record(account, &quota, &caps).await.unwrap();
    }

    /// A staged version of `len` bytes and its identity, with small stripes
    /// (`fps` frames) so tests get many stripes cheaply.
    async fn staged(&self, len: u64, fps: u32) -> (FileVersionId, VersionIdentity) {
        let version = self.pool.ns.stage_version(len).await.unwrap();
        let identity = VersionIdentity::new(
            PoolId::from_bytes([1; 16]),
            KeyId::new(1),
            version.id.get() as u64,
            VersionSalt::from_bytes([2; 32]),
            len,
            Profile::for_plaintext_len(len).unwrap(),
            fps,
        )
        .unwrap();
        (version.id, identity)
    }

    async fn reserve(
        &self,
        version: FileVersionId,
        identity: &VersionIdentity,
        hosts: &[&Host],
        unavailable: &HashSet<AccountId>,
    ) -> Result<Vec<HostPlan>, PlacementError> {
        let ids: Vec<_> = hosts.iter().map(|h| h.id).collect();
        self.ledger
            .reserve(
                version,
                identity,
                &ids,
                unavailable,
                Purpose::Write,
                PlacementPolicy::default(),
            )
            .await
    }

    async fn reserved_rows(&self) -> i64 {
        let pool = raw_pool(&self.pool.dir.path().join("metadata.sqlite3")).await;
        let n = sqlx::query_scalar("SELECT COUNT(*) FROM capacity_reservations")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        n
    }
}

#[tokio::test]
async fn hosts_are_planned_independently_and_undersized_hosts_reserve_nothing() {
    let w = World::new().await;
    let (h5, a5) = w.host("five", 5, 1 << 30).await;
    let (h8, a8) = w.host("eight", 8, 1 << 30).await;
    let (h13, a13) = w.host("thirteen", 13, 1 << 30).await;
    let (h4, a4) = w.host("four", 4, 1 << 30).await;
    // Just over 5 MiB in stripes of 4 frames: 20 full stripes of 3+2 and a
    // short last one.
    let len = 5 * MIB + 1000;
    let (version, identity) = w.staged(len, 4).await;
    assert_eq!(identity.stripe_count(), 21);
    let plans = w
        .reserve(version, &identity, &[&h5, &h8, &h13, &h4], &HashSet::new())
        .await
        .unwrap();
    assert_eq!(plans.len(), 4);

    let reservations = w.ledger.reservations(version).await.unwrap();
    for (plan, accounts) in plans.iter().zip([&a5, &a8, &a13]) {
        let placement = plan.outcome.as_ref().unwrap();
        assert_eq!(plan.profile, Profile::ThreeTwo, "never narrowed");
        assert_eq!(placement.stripes.len(), 21);
        let own: HashSet<AccountId> = accounts.iter().map(|a| a.id).collect();
        for stripe in &placement.stripes {
            let distinct: HashSet<_> = stripe.iter().collect();
            assert_eq!(distinct.len(), 5);
            assert!(
                stripe.iter().all(|a| own.contains(a)),
                "only the host's accounts"
            );
        }
        for total in &placement.totals {
            let r = reservations
                .iter()
                .find(|r| r.account == total.account)
                .unwrap();
            assert_eq!((r.bytes, r.objects), (total.bytes, total.objects));
        }
        assert_eq!(
            placement.totals.len(),
            accounts.len(),
            "all accounts share load"
        );
        let host_bytes: u64 = placement.totals.iter().map(|t| t.bytes).sum();
        assert_eq!(
            host_bytes,
            identity.host_stored_bytes().unwrap(),
            "exactly the stored size, the short last stripe included"
        );
    }
    assert_eq!(
        plans[3].outcome,
        Err(Blocked::TooFewEligibleAccounts {
            needed: 5,
            eligible: 4
        })
    );
    assert!(
        reservations
            .iter()
            .all(|r| a4.iter().all(|a| a.id != r.account)),
        "the blocked host reserves nothing"
    );
    let objects: u64 = reservations.iter().map(|r| r.objects).sum();
    assert_eq!(objects, 3 * 21 * 5);

    // The same request without the small host plans the others identically.
    let (other, other_identity) = w.staged(len, 4).await;
    w.ledger.release(version).await.unwrap();
    let again = w
        .reserve(other, &other_identity, &[&h5, &h8, &h13], &HashSet::new())
        .await
        .unwrap();
    assert_eq!(again[..], plans[..3]);
}

#[tokio::test]
async fn reservations_hold_space_until_released_or_settled() {
    let w = World::new().await;
    // 1+2 small files of 100 KiB: objects of 102_544 bytes. With 10%
    // headroom, 250_000 bytes per account hold exactly two such objects.
    let (host, accounts) = w.host("tight", 3, 250_000).await;
    let len = 100 * 1024;
    let (a, a_id) = w.staged(len, 16).await;
    let (b, b_id) = w.staged(len, 16).await;
    let (c, c_id) = w.staged(len, 16).await;
    for (v, id) in [(a, &a_id), (b, &b_id)] {
        let plans = w.reserve(v, id, &[&host], &HashSet::new()).await.unwrap();
        assert!(plans[0].outcome.is_ok());
    }
    let full = w
        .reserve(c, &c_id, &[&host], &HashSet::new())
        .await
        .unwrap();
    assert!(matches!(
        full[0].outcome,
        Err(Blocked::InsufficientCapacity {
            stripe: 0,
            needed: 3,
            fitting: 0
        })
    ));
    assert!(w.ledger.reservations(c).await.unwrap().is_empty());

    // Releasing one version frees its space for another.
    assert_eq!(w.ledger.release(a).await.unwrap(), 3);
    let plans = w
        .reserve(c, &c_id, &[&host], &HashSet::new())
        .await
        .unwrap();
    assert!(plans[0].outcome.is_ok());

    // Settling turns a reservation into observed usage: still counted.
    let settled = w.ledger.settle(b, accounts[0].id).await.unwrap();
    assert_eq!(
        (settled.objects, settled.bytes),
        (1, identity_object_len(&b_id))
    );
    let candidates = w.ledger.candidates(host.id, &HashSet::new()).await.unwrap();
    let first = &candidates[0];
    assert_eq!(first.capacity.unwrap().bytes.used, settled.bytes);
    assert_eq!(
        first.reserved_bytes, settled.bytes,
        "version c still reserved"
    );
    assert!(matches!(
        w.ledger.settle(b, accounts[0].id).await,
        Err(PlacementError::NoReservation { .. })
    ));
    let (d, d_id) = w.staged(len, 16).await;
    let still_full = w
        .reserve(d, &d_id, &[&host], &HashSet::new())
        .await
        .unwrap();
    assert!(still_full[0].outcome.is_err());
}

fn identity_object_len(identity: &VersionIdentity) -> u64 {
    identity.object_len(0).unwrap()
}

#[tokio::test]
async fn only_a_staged_version_of_the_right_size_reserves_once() {
    let w = World::new().await;
    let (host, _) = w.host("h", 5, 1 << 30).await;
    let (second, _) = w.host("h2", 5, 1 << 30).await;
    let none = HashSet::new();

    let (v, id) = w.staged(2 * MIB, 4).await;
    w.reserve(v, &id, &[&host], &none).await.unwrap();
    assert!(matches!(
        w.reserve(v, &id, &[&host], &none).await,
        Err(PlacementError::AlreadyReserved(_))
    ));

    let (wrong, _) = w.staged(2 * MIB, 4).await;
    let (_, bigger) = w.staged(3 * MIB, 4).await;
    assert!(matches!(
        w.reserve(wrong, &bigger, &[&host], &none).await,
        Err(PlacementError::VersionSizeMismatch { .. })
    ));
    assert!(matches!(
        w.reserve(FileVersionId::new(9999), &id, &[&host], &none)
            .await,
        Err(PlacementError::VersionNotFound(_))
    ));

    let (abandoned, abandoned_id) = w.staged(2 * MIB, 4).await;
    w.pool.ns.abandon_version(abandoned).await.unwrap();
    assert!(matches!(
        w.reserve(abandoned, &abandoned_id, &[&host], &none).await,
        Err(PlacementError::VersionNotStaged(_))
    ));
    let (committed, committed_id) = w.staged(2 * MIB, 4).await;
    w.pool
        .ns
        .commit_version(committed, &p("/f"), CommitPrecondition::Any)
        .await
        .unwrap();
    assert!(matches!(
        w.reserve(committed, &committed_id, &[&host], &none).await,
        Err(PlacementError::VersionNotStaged(_))
    ));

    // A bad request changes nothing, even for hosts listed before the error.
    let before = w.reserved_rows().await;
    let (fresh, fresh_id) = w.staged(2 * MIB, 4).await;
    assert!(matches!(
        w.reserve(fresh, &fresh_id, &[&second, &host, &second], &none)
            .await,
        Err(PlacementError::DuplicateHost(_))
    ));
    let ghost = Host {
        id: cloude_pool::hosts::HostId::new(second.id.get() + 100),
        ..second.clone()
    };
    assert!(matches!(
        w.reserve(fresh, &fresh_id, &[&second, &ghost], &none).await,
        Err(PlacementError::HostNotFound(_))
    ));
    assert_eq!(w.reserved_rows().await, before);
    assert!(w.reserve(fresh, &fresh_id, &[&second], &none).await.is_ok());
}

#[tokio::test]
async fn unavailable_disabled_and_unobserved_accounts_are_skipped_never_co_located() {
    let w = World::new().await;
    let (host, accounts) = w.host("six", 6, 1 << 30).await;
    let (v, id) = w.staged(2 * MIB, 4).await;

    let unavailable: HashSet<AccountId> = [accounts[1].id].into();
    let plans = w.reserve(v, &id, &[&host], &unavailable).await.unwrap();
    let placement = plans[0].outcome.as_ref().unwrap();
    assert_eq!(
        plans[0].ineligible,
        [(accounts[1].id, Ineligible::Unavailable)]
    );
    assert!(
        placement
            .stripes
            .iter()
            .flatten()
            .all(|a| *a != accounts[1].id)
    );
    w.ledger.release(v).await.unwrap();

    w.registry
        .set_account_enabled(accounts[0].id, false)
        .await
        .unwrap();
    let plans = w.reserve(v, &id, &[&host], &unavailable).await.unwrap();
    assert_eq!(
        plans[0].outcome,
        Err(Blocked::TooFewEligibleAccounts {
            needed: 5,
            eligible: 4
        })
    );
    assert!(w.ledger.reservations(v).await.unwrap().is_empty());

    // An account with no capacity observation is not assumed to have space.
    let (fresh_host, _) = w.host("unobserved", 0, 0).await;
    let root = w.roots.path().join("unobserved-x");
    std::fs::create_dir_all(&root).unwrap();
    let lone = w
        .registry
        .add_localdisk_account(fresh_host.id, "x", LocalDiskConfig::new(root))
        .await
        .unwrap();
    let candidates = w
        .ledger
        .candidates(fresh_host.id, &HashSet::new())
        .await
        .unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].account, lone.id);
    assert_eq!(candidates[0].capacity, None);
}

#[tokio::test]
async fn real_localdisk_quotas_feed_placement_and_unknown_limits_exclude() {
    let w = World::new().await;
    let host = w.registry.create_host("disks", "local").await.unwrap();
    let mut disks = Vec::new();
    for i in 0..6 {
        let root = w.roots.path().join(format!("disk-{i}"));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = LocalDiskConfig::new(root);
        if i > 0 {
            config.quota_bytes = Some(64 * MIB);
            config.max_objects = Some(1000);
            config.max_object_bytes = Some(16 * MIB);
        }
        let account = w
            .registry
            .add_localdisk_account(host.id, &format!("d{i}"), config)
            .await
            .unwrap();
        let disk = w.registry.open_localdisk(&account).await.unwrap();
        let quota = disk.quota().await.unwrap();
        w.ledger
            .record(account.id, &quota, &disk.capabilities())
            .await
            .unwrap();
        disks.push((account, disk));
    }
    // Some data already stored on one account counts against it.
    let mut body: &[u8] = &[0; 4096];
    disks[1]
        .1
        .put(
            &cloude_pool::hosts::ObjectName::new("existing").unwrap(),
            4096,
            &mut body,
        )
        .await
        .unwrap();
    let quota: Quota = disks[1].1.quota().await.unwrap();
    w.ledger
        .record(disks[1].0.id, &quota, &disks[1].1.capabilities())
        .await
        .unwrap();

    let (v, id) = w.staged(3 * MIB, 8).await;
    let plans = w.reserve(v, &id, &[&host], &HashSet::new()).await.unwrap();
    assert_eq!(
        plans[0].ineligible,
        [(disks[0].0.id, Ineligible::BytesUnknown)]
    );
    assert!(plans[0].outcome.is_ok());
    let candidates = w.ledger.candidates(host.id, &HashSet::new()).await.unwrap();
    assert_eq!(candidates[1].capacity.unwrap().bytes.used, 4096);

    // Reservations and observations survive a restart.
    let reserved = w.ledger.reservations(v).await.unwrap();
    drop(disks);
    let w = w.restart().await;
    assert_eq!(w.ledger.reservations(v).await.unwrap(), reserved);
    let candidates = w.ledger.candidates(host.id, &HashSet::new()).await.unwrap();
    assert_eq!(candidates[1].capacity.unwrap().bytes.used, 4096);
    assert_eq!(
        candidates[0].capacity.unwrap().bytes.limit,
        Limit::Unknown,
        "unknown stays unknown"
    );
}

#[tokio::test]
async fn concurrent_reservations_never_overcommit() {
    let w = World::new().await;
    // Each of 5 accounts holds three 100 KiB-version objects after headroom.
    let (host, _) = w.host("shared", 5, 380_000).await;
    let len = 100 * 1024;
    let mut versions = Vec::new();
    for _ in 0..12 {
        versions.push(w.staged(len, 16).await);
    }
    let ledger = Arc::new(w.ledger.clone());
    let tasks: Vec<_> = versions
        .into_iter()
        .map(|(v, id)| {
            let ledger = Arc::clone(&ledger);
            let host = host.id;
            tokio::spawn(async move {
                ledger
                    .reserve(
                        v,
                        &id,
                        &[host],
                        &HashSet::new(),
                        Purpose::Write,
                        PlacementPolicy::default(),
                    )
                    .await
                    .unwrap()
                    .remove(0)
                    .outcome
                    .is_ok()
            })
        })
        .collect();
    let mut placed = 0;
    for task in tasks {
        placed += usize::from(task.await.unwrap());
    }
    // 1+2: three accounts per version, 5 accounts x 3 objects = 15 objects,
    // so at most 5 versions.
    assert_eq!(placed, 5);
    let candidates = w.ledger.candidates(host.id, &HashSet::new()).await.unwrap();
    for c in &candidates {
        assert!(c.reserved_bytes <= 342_000, "{c:?}");
        assert_eq!(c.reserved_objects, 3);
    }
}

#[tokio::test]
async fn database_backstops_guard_reservations_and_observations() {
    let w = World::new().await;
    let (host, accounts) = w.host("h", 5, 1 << 30).await;
    let (v, id) = w.staged(2 * MIB, 4).await;
    w.reserve(v, &id, &[&host], &HashSet::new()).await.unwrap();
    w.pool
        .ns
        .commit_version(v, &p("/done"), CommitPrecondition::Any)
        .await
        .unwrap();
    // A committed version that never reserved: only the trigger can refuse it.
    let (unreserved, _) = w.staged(2 * MIB, 4).await;
    w.pool
        .ns
        .commit_version(unreserved, &p("/other"), CommitPrecondition::Any)
        .await
        .unwrap();
    let pool = raw_pool(&w.pool.dir.path().join("metadata.sqlite3")).await;
    let account = accounts[0].id.get();
    for (sql, bind) in [
        // A committed version cannot gain reservations.
        (
            "INSERT INTO capacity_reservations VALUES (?1, 2, 1, 1, 0)",
            unreserved.get(),
        ),
        (
            "INSERT INTO capacity_reservations VALUES (9999, ?1, 1, 1, 0)",
            account,
        ),
        (
            "UPDATE capacity_reservations SET bytes = -1 WHERE account_id = ?1",
            account,
        ),
        (
            "UPDATE account_capacity SET bytes_limit = NULL WHERE account_id = ?1",
            account,
        ),
        (
            "UPDATE account_capacity SET bytes_limit_kind = 'lots' WHERE account_id = ?1",
            account,
        ),
        (
            "INSERT INTO account_capacity (account_id, observed_at_ms, bytes_used, \
          bytes_limit_kind, objects_used, objects_limit_kind, max_object_kind) \
          VALUES (?1, 0, 0, 'unknown', 0, 'unknown', 'unknown')",
            9999,
        ),
    ] {
        assert!(
            sqlx::query(sql).bind(bind).execute(&pool).await.is_err(),
            "{sql}"
        );
    }
    pool.close().await;
}
