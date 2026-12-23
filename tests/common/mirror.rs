//! Hosts of local accounts behind fault switches, with a pool and its
//! mirror jobs, for the mirror tests.

#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use cloude_pool::clock::{Clock, FakeClock, SystemClock};
use cloude_pool::hosts::{
    AccountId, Backend, Condition, Faults, FaultyBackend, Health, HealthOptions, HostId,
    LocalDiskConfig, Registry,
};
use cloude_pool::mirrors::{JobState, Mirrors};
use cloude_pool::namespace::{Actor, CommitPrecondition, FileVersionId, MirrorChoice};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions};

use super::{TestPool, metadata_path, p, raw_pool};

pub const MIB: u64 = 1024 * 1024;

pub type Wrap = fn(AccountId, Arc<dyn Backend>) -> Arc<dyn Backend>;

pub struct World {
    pub t: Option<TestPool>,
    pub roots: tempfile::TempDir,
    pub faults: HashMap<AccountId, Arc<Faults>>,
    pub hosts: Vec<(HostId, String, Vec<AccountId>)>,
    /// Accounts the next `open` leaves out, as unavailable.
    pub closed: Vec<AccountId>,
    /// While set, the next `open` observes the accounts' health, and
    /// deadlines, backoff, and faults run on this clock.
    pub clock: Option<Arc<FakeClock>>,
    /// Wraps the backend of an account at the next `open`.
    pub wrap: Option<Wrap>,
    pub pool: Option<Arc<Pool>>,
    pub mirrors: Option<Arc<Mirrors>>,
}

impl World {
    pub async fn new() -> Self {
        Self {
            t: Some(TestPool::new().await),
            roots: tempfile::tempdir().unwrap(),
            faults: HashMap::new(),
            hosts: Vec::new(),
            closed: Vec::new(),
            clock: None,
            wrap: None,
            pool: None,
            mirrors: None,
        }
    }

    pub fn t(&self) -> &TestPool {
        self.t.as_ref().unwrap()
    }

    /// A host of `accounts` local accounts; it starts as no target at all.
    pub async fn host(&mut self, label: &str, accounts: usize) -> HostId {
        let registry = Registry::new(&self.t().store);
        let ledger = CapacityLedger::new(&self.t().store);
        let host = registry.create_host(label, "local").await.unwrap().id;
        let mut ids = Vec::new();
        for i in 0..accounts {
            let root = self.roots.path().join(format!("{label}-{i}"));
            std::fs::create_dir_all(&root).unwrap();
            let mut config = LocalDiskConfig::new(root);
            config.quota_bytes = Some(1 << 30);
            config.max_objects = Some(100_000);
            config.max_object_bytes = Some(256 * MIB);
            let account = registry
                .add_localdisk_account(host, &format!("a{i}"), config)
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
            ids.push(account.id);
        }
        self.hosts.push((host, label.to_owned(), ids));
        host
    }

    pub fn accounts(&self, host: HostId) -> &[AccountId] {
        &self.hosts.iter().find(|(h, _, _)| *h == host).unwrap().2
    }

    pub async fn choose(&self, path: &str, host: HostId, choice: Option<MirrorChoice>) {
        self.t()
            .ns
            .set_mirror_choice(&p(path), host, choice, &Actor::system())
            .await
            .unwrap();
    }

    /// Opens the pool (four 64 KiB frames per stripe) and the jobs.
    pub async fn open(&mut self) {
        let registry = Registry::new(&self.t().store);
        let mut set = BackendSet::new();
        self.faults.clear();
        let clock = match &self.clock {
            Some(fake) => Arc::clone(fake) as Arc<dyn Clock>,
            None => Arc::new(SystemClock::new()),
        };
        for host in registry.hosts().await.unwrap() {
            for account in registry.accounts(host.id).await.unwrap() {
                if self.closed.contains(&account.id) {
                    continue;
                }
                let disk = registry.open_localdisk(&account).await.unwrap();
                let faulty = FaultyBackend::new(disk, Arc::clone(&clock));
                self.faults.insert(account.id, faulty.faults());
                let backend: Arc<dyn Backend> = Arc::new(faulty);
                let backend = match self.wrap {
                    Some(wrap) => wrap(account.id, backend),
                    None => backend,
                };
                set.insert(account.id, backend);
            }
        }
        if let Some(fake) = &self.clock {
            let options = HealthOptions::default();
            let health = Health::load(&self.t().store, clock, fake.clone(), options)
                .await
                .unwrap();
            set.monitor(&registry, health).await.unwrap();
        }
        let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
        let options = PoolOptions {
            frames_per_stripe: Some(4),
            ..PoolOptions::default()
        };
        let (pool, _) = Pool::open(&self.t().store, keys, set, options)
            .await
            .unwrap();
        let pool = Arc::new(pool);
        self.mirrors = Some(Arc::new(
            Mirrors::open(&self.t().store, Arc::clone(&pool))
                .await
                .unwrap(),
        ));
        self.pool = Some(pool);
    }

    /// Closes and reopens everything, like a daemon restart.
    pub async fn restart(&mut self) {
        self.mirrors = None;
        self.pool = None;
        let t = self.t.take().unwrap().restart().await;
        self.t = Some(t);
        self.open().await;
    }

    pub fn mirrors(&self) -> &Mirrors {
        self.mirrors.as_ref().unwrap()
    }

    pub fn health(&self) -> &Arc<Health> {
        self.pool().backends().health().unwrap()
    }

    pub fn pool(&self) -> &Pool {
        self.pool.as_ref().unwrap()
    }

    pub async fn put(&self, path: &str, bytes: &[u8]) -> FileVersionId {
        let hosts: Vec<HostId> = self
            .t()
            .ns
            .write_targets(&p(path))
            .await
            .unwrap()
            .into_iter()
            .collect();
        let staged = self
            .pool()
            .write(&hosts, bytes.len() as u64, &mut &bytes[..])
            .await
            .unwrap();
        self.pool()
            .commit(staged.version, &p(path), CommitPrecondition::Any)
            .await
            .unwrap();
        staged.version
    }

    pub async fn read(&self, path: &str) -> Vec<u8> {
        let len = self
            .t()
            .ns
            .stat(&p(path))
            .await
            .unwrap()
            .size_bytes
            .unwrap();
        let mut out = Vec::new();
        self.pool()
            .read_path(&p(path), 0..len, &mut out)
            .await
            .unwrap();
        out
    }

    pub async fn complete_on(&self, version: FileVersionId, host: HostId) -> bool {
        self.pool()
            .host_copies(version)
            .await
            .unwrap()
            .iter()
            .any(|c| c.host == host && c.is_complete())
    }

    pub fn set_down(&self, host: HostId, down: bool) {
        for account in self.accounts(host) {
            let faults = &self.faults[account];
            if down {
                faults.set(Condition::Unavailable, None);
            } else {
                faults.clear(Condition::Unavailable);
            }
        }
    }

    pub fn objects_on(&self, host: HostId) -> usize {
        let label = &self.hosts.iter().find(|(h, _, _)| *h == host).unwrap().1;
        (0..self.accounts(host).len())
            .map(|i| {
                let dir: PathBuf = self.roots.path().join(format!("{label}-{i}/objects"));
                std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
            })
            .sum()
    }

    pub async fn sql_i64(&self, sql: &str) -> i64 {
        let raw = raw_pool(&metadata_path(self.t().dir.path())).await;
        let n = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(&raw)
            .await
            .unwrap();
        raw.close().await;
        n
    }

    pub async fn job_states(&self) -> Vec<(JobState, String)> {
        let mut jobs = self.mirrors().jobs(100).await.unwrap();
        jobs.reverse();
        jobs.into_iter().map(|j| (j.state, j.detail)).collect()
    }
}
