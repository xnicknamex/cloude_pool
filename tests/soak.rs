//! A long mixed run (M7-1): writes, reads, policy edits, outages, damage,
//! drains, a lost account per host, deletions, stops, and restarts in an
//! order drawn from a seed. No read ever returns wrong bytes; once every
//! fault is over, each mirror alone serves every file, and nothing is left
//! over. Longer: `CLOUDE_POOL_SOAK=<seed>:<steps> cargo test --test soak -- --ignored`

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use cloude_pool::hosts::{AccountId, Condition, HostId, Lifecycle, Registry};
use cloude_pool::mirrors::{MirrorChange, MirrorError, RETRY_AFTER_MS};
use cloude_pool::namespace::{
    Actor, CommitPrecondition, MirrorChoice, MoveMode, NamespaceError, NodeKind,
};
use cloude_pool::storage::pool::{CopyDepth, PoolError};
use common::mirror::World;
use common::{data, integrity_check, metadata_path, names, orphan_count, p, raw_pool};

const HOUR: i64 = 3600 * 1000;
const DAY: i64 = 24 * HOUR;
const DIRS: u64 = 4;
const FILES: u64 = 5;

struct Rng(u64);

impl Rng {
    /// Uniform enough in `0..n`.
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }
}

struct Soak {
    w: World,
    rng: Rng,
    hosts: Vec<HostId>,
    /// What every file must hold.
    files: BTreeMap<String, Arc<Vec<u8>>>,
    now: i64,
    /// The host that is out, and the account whose login expired.
    down: Option<HostId>,
    expired: Option<AccountId>,
    lost: Vec<(HostId, AccountId)>,
    damaged: BTreeSet<HostId>,
    /// How often each kind of step took effect.
    did: BTreeMap<&'static str, u32>,
}

fn system() -> Actor<'static> {
    Actor::system()
}

/// Refusals that only an outage explains.
fn outage(e: &PoolError) -> bool {
    match e {
        PoolError::HostsOut { .. }
        | PoolError::NoHostPlaced { .. }
        | PoolError::NoCompleteHost { .. }
        | PoolError::NotEnoughShards { .. } => true,
        PoolError::WriteAborted { cause, .. } => outage(cause),
        _ => false,
    }
}

impl Soak {
    async fn new(seed: u64) -> Self {
        let mut w = World::new().await;
        let mut hosts = Vec::new();
        for (label, accounts) in [("A", 6), ("B", 8), ("C", 13)] {
            let host = w.host(label, accounts).await;
            w.choose("/", host, Some(MirrorChoice::Include)).await;
            hosts.push(host);
        }
        w.open().await;
        for d in 0..DIRS {
            w.t().ns.create_dir(&p(&format!("/d{d}"))).await.unwrap();
        }
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        Self {
            w,
            rng: Rng(seed),
            hosts,
            files: BTreeMap::new(),
            now: since.as_millis() as i64,
            down: None,
            expired: None,
            lost: Vec::new(),
            damaged: BTreeSet::new(),
            did: BTreeMap::new(),
        }
    }

    fn count(&mut self, what: &'static str) {
        *self.did.entry(what).or_default() += 1;
    }

    fn healthy(&self) -> bool {
        self.down.is_none() && self.expired.is_none()
    }

    fn path(&mut self) -> String {
        format!("/d{}/f{}", self.rng.below(DIRS), self.rng.below(FILES))
    }

    fn some_file(&mut self) -> Option<String> {
        let n = self.files.len() as u64;
        let at = self.rng.below(n.max(1)) as usize;
        self.files.keys().nth(at).cloned()
    }

    fn some_host(&mut self) -> HostId {
        self.hosts[self.rng.below(3) as usize]
    }

    fn some_account(&mut self, host: HostId) -> AccountId {
        let n = self.w.accounts(host).len() as u64;
        self.w.accounts(host)[self.rng.below(n) as usize]
    }

    fn bytes(&mut self) -> Vec<u8> {
        let len = match self.rng.below(5) {
            0 => 0,
            1 | 2 => self.rng.below(5000),
            _ => self.rng.below(900_000),
        };
        data(len, self.rng.below(u64::MAX))
    }

    async fn write(w: &World, path: &str, bytes: &[u8]) -> Result<(), PoolError> {
        let hosts: Vec<HostId> = w
            .t()
            .ns
            .write_targets(&p(path))
            .await?
            .into_iter()
            .collect();
        let staged = w
            .pool()
            .write(&hosts, bytes.len() as u64, &mut &bytes[..])
            .await?;
        w.pool()
            .commit(staged.version, &p(path), CommitPrecondition::Any)
            .await?;
        Ok(())
    }

    /// Checks a finished write and takes it into the model.
    fn wrote(&mut self, path: String, bytes: Vec<u8>, result: Result<(), PoolError>) {
        match result {
            Ok(()) => {
                self.files.insert(path, Arc::new(bytes));
                self.count("write");
            }
            Err(e) if outage(&e) && !self.healthy() => self.count("write refused"),
            Err(e) => panic!("write of {path}: {e:?}"),
        }
    }

    async fn read(w: &World, path: &str, expected: &[u8], healthy: bool) {
        let mut out = Vec::new();
        let read = w
            .pool()
            .read_path(&p(path), 0..expected.len() as u64, &mut out)
            .await;
        match read {
            Ok(_) => assert!(out == expected, "{path} has other bytes"),
            Err(e) => {
                assert!(outage(&e) && !healthy, "read of {path}: {e:?}");
                assert!(expected.starts_with(&out), "{path} sent wrong bytes");
            }
        }
    }

    async fn delete(&mut self, path: &str) {
        self.w.t().ns.delete(&p(path)).await.unwrap();
        self.files.remove(path);
        self.count("delete");
    }

    async fn edit_policy(&mut self) {
        let host = self.some_host();
        let path = match self.rng.below(4) {
            0 => "/".to_owned(),
            1 | 2 => format!("/d{}", self.rng.below(DIRS)),
            _ => self.some_file().unwrap_or("/".into()),
        };
        let choice = match self.rng.below(5) {
            0 | 1 => Some(MirrorChoice::Exclude),
            2 if path != "/" => None,
            _ => Some(MirrorChoice::Include),
        };
        let change = MirrorChange {
            choice,
            replace_below: self.rng.below(4) == 0,
        };
        let seen = match self.w.mirrors().preview(&p(&path), host, change).await {
            Ok(seen) => seen,
            Err(e) => panic!("preview of {path}: {e:?}"),
        };
        let result = self
            .w
            .mirrors()
            .confirm(&p(&path), host, change, seen.token, &system())
            .await;
        match result {
            Ok(_) => self.count("policy change"),
            Err(MirrorError::TooFewMirrors { .. })
            | Err(MirrorError::Namespace(NamespaceError::NoMirrorTarget(_))) => {
                self.count("policy refused");
            }
            Err(e) => panic!("policy of {path}: {e:?}"),
        }
    }

    /// Ends the outage there is, or starts one.
    async fn toggle_outage(&mut self) {
        if let Some(host) = self.down.take() {
            self.w.set_down_open(host, false);
        } else if let Some(account) = self.expired.take() {
            if let Some(faults) = self.w.faults.get(&account) {
                faults.clear(Condition::AuthExpired);
            }
        } else if self.rng.below(2) == 0 {
            let host = self.some_host();
            self.w.set_down_open(host, true);
            self.down = Some(host);
            self.count("host outage");
        } else {
            let host = self.some_host();
            let account = self.some_account(host);
            if let Some(faults) = self.w.faults.get(&account) {
                faults.set(Condition::AuthExpired, None);
                self.expired = Some(account);
                self.count("expired login");
            }
        }
    }

    /// Damages one stored object of a host, once per host.
    async fn damage(&mut self) {
        let host = self.some_host();
        let account = self.some_account(host);
        if self.damaged.contains(&host) || self.lost.iter().any(|(h, _)| *h == host) {
            return;
        }
        let dir = self.objects_dir(host, account);
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        names.sort();
        let Some(path) = names.first() else { return };
        let mut bytes = std::fs::read(path).unwrap();
        let at = self.rng.below(bytes.len() as u64) as usize;
        bytes[at] ^= 0x40;
        std::fs::write(path, bytes).unwrap();
        self.damaged.insert(host);
        self.count("damage");
    }

    fn objects_dir(&self, host: HostId, account: AccountId) -> std::path::PathBuf {
        let (_, label, accounts) = self.w.hosts.iter().find(|(h, _, _)| *h == host).unwrap();
        let i = accounts.iter().position(|a| *a == account).unwrap();
        self.w.roots.path().join(format!("{label}-{i}/objects"))
    }

    async fn leaving(&self, host: HostId) -> Option<(AccountId, Lifecycle)> {
        let registry = Registry::new(&self.w.t().store);
        let accounts = registry.accounts(host).await.unwrap();
        accounts
            .into_iter()
            .find(|a| a.lifecycle != Lifecycle::Active)
            .map(|a| (a.id, a.lifecycle))
    }

    /// Starts, pauses, resumes, or ends a drain on a host.
    async fn drain(&mut self) {
        let host = self.some_host();
        let action = self.rng.below(4);
        let m = self.w.mirrors.clone().unwrap();
        match self.leaving(host).await {
            None => {
                let account = self.some_account(host);
                match m.start_drain(account, &system()).await {
                    Ok(()) => self.count("drain"),
                    Err(MirrorError::DrainBlocked(_)) => self.count("drain refused"),
                    Err(e) => panic!("drain: {e:?}"),
                }
            }
            Some((account, Lifecycle::Draining)) if action == 0 => {
                m.stop_drain(account, &system()).await.unwrap();
                self.count("drain ended");
            }
            Some((account, Lifecycle::Draining)) => {
                m.set_drain_paused(account, action == 1, &system())
                    .await
                    .unwrap();
            }
            Some(_) => {}
        }
    }

    /// Wipes an account and declares it lost, once per host; or takes a
    /// wiped one back.
    async fn lose(&mut self) {
        let host = self.some_host();
        let m = self.w.mirrors.clone().unwrap();
        let known = self.lost.iter().find(|(h, _)| *h == host).copied();
        match (known, self.leaving(host).await) {
            (None, None) if !self.damaged.contains(&host) => {
                let account = self.some_account(host);
                for entry in std::fs::read_dir(self.objects_dir(host, account)).unwrap() {
                    std::fs::remove_file(entry.unwrap().path()).unwrap();
                }
                let seen = m.loss_preview(account).await.unwrap();
                m.declare_lost(account, seen.token, &system())
                    .await
                    .unwrap();
                self.w.closed.push(account);
                self.w.faults.remove(&account);
                if self.expired == Some(account) {
                    self.expired = None;
                }
                self.lost.push((host, account));
                self.count("lost account");
            }
            (Some((_, account)), Some((left, Lifecycle::DeclaredLost))) if left == account => {
                m.account_returned(account, &system()).await.unwrap();
                self.w.closed.retain(|a| *a != account);
                self.count("returned account");
                self.restart().await;
            }
            _ => {}
        }
    }

    async fn restart(&mut self) {
        self.w.restart().await;
        // Faults are switches of the wrapper, which is new.
        if let Some(host) = self.down {
            self.w.set_down_open(host, true);
        }
        if let Some(account) = self.expired {
            self.w.faults[&account].set(Condition::AuthExpired, None);
        }
        self.count("restart");
    }

    /// Background work, sometimes stopped in the middle, next to a write, a
    /// delete, and a read.
    async fn busy(&mut self) {
        let stop = self.rng.below(3) == 0;
        let limit = if stop {
            for faults in self.w.faults.values() {
                faults.set_latency(Duration::from_millis(3));
            }
            Duration::from_millis(20 + self.rng.below(200))
        } else {
            Duration::from_secs(600)
        };
        let (path, bytes) = (self.path(), self.bytes());
        let gone = self.some_file().filter(|f| *f != path);
        let seen = self
            .some_file()
            .filter(|f| *f != path && Some(f) != gone.as_ref());
        let (w, now, healthy) = (&self.w, self.now, self.healthy());
        let (stepped, wrote, (), ()) = tokio::join!(
            tokio::time::timeout(limit, w.mirrors().step(now)),
            Self::write(w, &path, &bytes),
            async {
                if let Some(gone) = &gone {
                    w.t().ns.delete(&p(gone)).await.unwrap();
                }
            },
            async {
                if let Some(seen) = &seen {
                    Self::read(w, seen, &self.files[seen], healthy).await;
                }
            }
        );
        match stepped {
            Ok(report) => {
                report.unwrap();
                self.count("jobs");
            }
            Err(_) => self.count("jobs stopped"),
        }
        self.wrote(path, bytes, wrote);
        if let Some(gone) = gone {
            self.files.remove(&gone);
        }
        for faults in self.w.faults.values() {
            faults.set_latency(Duration::ZERO);
        }
        if stop {
            // As after a crash: the run is found and cleaned up at the start.
            self.restart().await;
        }
    }

    async fn step(&mut self) {
        self.now += self.rng.below(2 * HOUR as u64) as i64;
        match self.rng.below(100) {
            0..=24 => {
                let (path, bytes) = (self.path(), self.bytes());
                let result = Self::write(&self.w, &path, &bytes).await;
                self.wrote(path, bytes, result);
            }
            25..=39 => {
                if let Some(path) = self.some_file() {
                    let bytes = Arc::clone(&self.files[&path]);
                    Self::read(&self.w, &path, &bytes, self.healthy()).await;
                    self.count("read");
                }
            }
            40..=44 => {
                if let Some(path) = self.some_file() {
                    self.delete(&path).await;
                }
            }
            45..=46 => {
                let dir = format!("/d{}", self.rng.below(DIRS));
                self.delete(&dir).await;
                self.files.retain(|f, _| !f.starts_with(&format!("{dir}/")));
                self.w.t().ns.create_dir(&p(&dir)).await.unwrap();
            }
            47..=52 => {
                let (from, to) = (self.some_file(), self.path());
                if let Some(from) = from.filter(|f| *f != to) {
                    let copy = self.rng.below(2) == 0;
                    let done = if copy {
                        let hosts = self.w.t().ns.write_targets(&p(&to)).await.unwrap();
                        let hosts: Vec<HostId> = hosts.into_iter().collect();
                        self.w
                            .pool()
                            .copy(
                                &p(&from),
                                &p(&to),
                                MoveMode::Replace,
                                CopyDepth::Infinity,
                                &hosts,
                                &system(),
                            )
                            .await
                            .map(|_| ())
                    } else {
                        self.w
                            .t()
                            .ns
                            .move_node(&p(&from), &p(&to), MoveMode::Replace)
                            .await
                            .unwrap();
                        Ok(())
                    };
                    match done {
                        Ok(()) => {
                            let bytes = Arc::clone(&self.files[&from]);
                            if !copy {
                                self.files.remove(&from);
                            }
                            self.files.insert(to, bytes);
                            self.count(if copy { "copy" } else { "move" });
                        }
                        Err(e) => assert!(outage(&e) && !self.healthy(), "copy: {e:?}"),
                    }
                }
            }
            53..=60 => self.edit_policy().await,
            61..=66 => self.toggle_outage().await,
            67..=69 => self.damage().await,
            70..=74 => self.drain().await,
            75..=77 => self.lose().await,
            78..=90 => self.busy().await,
            91..=94 => {
                self.w.mirrors().scrub(self.now).await.unwrap();
                self.count("verification");
            }
            95..=97 => {
                self.now += DAY;
                self.w.mirrors().reclaim(self.now).await.unwrap();
                self.count("reclaim");
            }
            _ => self.restart().await,
        }
    }

    async fn zero(&self, what: &str, sql: &str) {
        assert_eq!(self.w.sql_i64(sql).await, 0, "{what}");
    }

    /// Rules that hold after every step.
    async fn assert_rules(&self) {
        self.zero(
            "a slot is stored twice",
            "SELECT COUNT(*) FROM (SELECT 1 FROM shard_objects WHERE state = 'stored' AND \
             retiring = 0 GROUP BY version_id, host_id, stripe, shard_index HAVING COUNT(*) > 1)",
        )
        .await;
        self.zero(
            "two indexes of a stripe share an account",
            "SELECT COUNT(*) FROM (SELECT 1 FROM shard_objects WHERE state <> 'absent' \
             GROUP BY version_id, host_id, stripe, account_id HAVING COUNT(*) > 1)",
        )
        .await;
    }

    /// Ends every fault, lets the work finish, and checks everything.
    async fn finish(mut self) -> BTreeMap<&'static str, u32> {
        while !self.healthy() {
            self.toggle_outage().await;
        }
        for host in self.hosts.clone() {
            if let Some((account, Lifecycle::Draining)) = self.leaving(host).await {
                let m = self.w.mirrors();
                m.set_drain_paused(account, false, &system()).await.unwrap();
            }
        }
        self.restart().await;
        // A cancelled job waits for the owner; a repair of everything is
        // what the owner would ask for here.
        for host in self.hosts.clone() {
            let m = self.w.mirrors();
            m.repair(&p("/"), host, &system()).await.unwrap();
        }
        let mut quiet = false;
        for _ in 0..20 {
            self.now += RETRY_AFTER_MS + 1;
            let report = self.w.mirrors().step(self.now).await.unwrap();
            quiet = report.is_empty();
            if quiet {
                break;
            }
        }
        assert!(quiet, "work remains: {:?}", self.w.job_states().await);
        self.now += 60 * DAY;
        for _ in 0..10 {
            self.now += DAY;
            self.w.mirrors().reclaim(self.now).await.unwrap();
        }

        let mut tree = BTreeSet::new();
        for d in 0..DIRS {
            let dir = format!("/d{d}");
            let node = self.w.t().ns.stat(&p(&dir)).await.unwrap();
            assert_eq!(node.kind, NodeKind::Directory);
            for name in names(&self.w.t().ns, &dir).await {
                tree.insert(format!("{dir}/{name}"));
            }
        }
        assert_eq!(tree, self.files.keys().cloned().collect());

        // Each target of a file serves it alone.
        for &host in &self.hosts {
            for &other in self.hosts.iter().filter(|h| **h != host) {
                self.w.set_down_open(other, true);
            }
            for (path, bytes) in &self.files {
                let targets = self.w.t().ns.write_targets(&p(path)).await.unwrap();
                if targets.contains(&host) {
                    Self::read(&self.w, path, bytes, true).await;
                }
            }
            for &other in &self.hosts {
                self.w.set_down_open(other, false);
            }
        }

        self.assert_rules().await;
        self.zero(
            "space is still reserved",
            "SELECT COUNT(*) FROM capacity_reservations",
        )
        .await;
        // An upload to a lost account stays given up until it returns.
        self.zero(
            "a shard is still planned",
            "SELECT COUNT(*) FROM shard_objects s JOIN accounts a ON a.id = s.account_id \
             WHERE s.state = 'planned' AND NOT (s.retiring = 1 AND a.lifecycle = 'declared_lost')",
        )
        .await;
        for &host in &self.hosts {
            for &account in self.w.accounts(host) {
                if self.w.closed.contains(&account) {
                    continue;
                }
                let files = std::fs::read_dir(self.objects_dir(host, account))
                    .unwrap()
                    .count();
                let id = account.get();
                let rows = format!(
                    "SELECT COUNT(*) FROM shard_objects WHERE account_id = {id} \
                     AND state <> 'absent'"
                );
                assert_eq!(
                    files as i64,
                    self.w.sql_i64(&rows).await,
                    "objects of {account:?}"
                );
            }
        }
        let raw = raw_pool(&metadata_path(self.w.t().dir.path())).await;
        assert_eq!(integrity_check(&raw).await, "ok");
        assert_eq!(orphan_count(&raw).await, 0);
        raw.close().await;
        self.did
    }
}

impl World {
    /// Like `set_down`, leaving out accounts that are not open.
    fn set_down_open(&self, host: HostId, down: bool) {
        for account in self.accounts(host) {
            let Some(faults) = self.faults.get(account) else {
                continue;
            };
            if down {
                faults.set(Condition::Unavailable, None);
            } else {
                faults.clear(Condition::Unavailable);
            }
        }
    }
}

async fn run(seed: u64, steps: u64) -> BTreeMap<&'static str, u32> {
    let mut soak = Soak::new(seed).await;
    for step in 0..steps {
        // Shown when the test fails: enough to repeat it.
        println!("seed {seed} step {step} {:?}", soak.did);
        soak.step().await;
        soak.assert_rules().await;
    }
    let did = soak.finish().await;
    println!("seed {seed}, {steps} steps: {did:?}");
    did
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_mixed_run_keeps_every_byte() {
    let did = run(1, 250).await;
    for kind in ["write", "policy change", "drain", "lost account", "restart"] {
        assert!(did.contains_key(kind), "no {kind}: {did:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "long; set CLOUDE_POOL_SOAK=<seed>:<steps>"]
async fn a_long_mixed_run_keeps_every_byte() {
    let given = std::env::var("CLOUDE_POOL_SOAK").unwrap_or("2:3000".into());
    let (seed, steps) = given.split_once(':').expect("<seed>:<steps>");
    run(seed.parse().unwrap(), steps.parse().unwrap()).await;
}
