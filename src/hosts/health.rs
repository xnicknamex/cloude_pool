//! Account health (M6-1, ADR 0014 section 2): what the pool has observed
//! about each opened account, and the guard that acts on it.
//!
//! [`Health::guard`] wraps an account's backend. Every operation then has a
//! deadline, its outcome updates the account's health, and while the account
//! is out the guard refuses at once instead of asking it again. Only
//! [`Health::probe_due`] (after a growing, jittered delay) or the owner's
//! [`Health::check`] asks, with the cheap `check` operation.
//!
//! Health is evidence about availability. It never marks an object absent,
//! changes a lifecycle, or starts a repair. An account without an opened
//! backend (its plugin is missing or disabled) is not observed at all.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::Notify;

use super::{
    AccountId, Backend, BackendError, Body, BoxFuture, Capabilities, HostId, Limit, ListCursor,
    ListPage, ObjectName, Quota, RegistryError, Sink, StoredObject,
};
use crate::clock::{Clock, WallClock};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, MetadataStore, in_transaction};

/// Probes that run at once.
const PARALLEL_PROBES: usize = 8;
/// Longest wait between two looks at the schedule.
const MAX_WAIT_MS: i64 = 60_000;
/// A provider's `Retry-After` is honored up to this long.
const MAX_RETRY_AFTER_MS: i64 = 7 * 24 * 3600 * 1000;

/// Deadlines and backoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HealthOptions {
    /// Deadline of every operation that moves no content.
    pub request_deadline: Duration,
    /// Slowest transfer allowed, on top of `request_deadline`.
    pub min_bytes_per_sec: u64,
    /// Consecutive failures after which an account counts as unavailable.
    pub failures_to_open: u32,
    /// First delay before a probe; it doubles up to `max_backoff`.
    pub min_backoff: Duration,
    pub max_backoff: Duration,
    /// How often a full account's quota is read again.
    pub quota_refresh: Duration,
}

impl Default for HealthOptions {
    fn default() -> Self {
        Self {
            request_deadline: Duration::from_secs(30),
            min_bytes_per_sec: 128 * 1024,
            failures_to_open: 3,
            min_backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(15 * 60),
            quota_refresh: Duration::from_secs(15 * 60),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthState {
    Valid,
    /// Login required. Probed at the longest backoff.
    Expired,
    /// Needs the owner; never probed on its own.
    Blocked,
}

impl AuthState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Expired => "expired",
            Self::Blocked => "blocked",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        [Self::Valid, Self::Expired, Self::Blocked]
            .into_iter()
            .find(|s| s.as_str() == raw)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reachability {
    Healthy,
    /// Failed lately, but not often enough to stop using it.
    Suspect,
    RateLimited,
    Unavailable,
}

impl Reachability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Suspect => "suspect",
            Self::RateLimited => "rate_limited",
            Self::Unavailable => "unavailable",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        [
            Self::Healthy,
            Self::Suspect,
            Self::RateLimited,
            Self::Unavailable,
        ]
        .into_iter()
        .find(|s| s.as_str() == raw)
    }

    fn is_open(self) -> bool {
        matches!(self, Self::Healthy | Self::Suspect)
    }
}

/// What is known about one account. The dimensions are independent: an
/// account can be full and logged out at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountHealth {
    pub auth: AuthState,
    pub reach: Reachability,
    /// Its bytes or object slots ran out. Reads are not affected.
    pub full: bool,
    pub failures: u32,
    pub next_probe_at_ms: Option<i64>,
    pub out_since_ms: Option<i64>,
    pub last_ok_at_ms: Option<i64>,
    pub last_failure_at_ms: Option<i64>,
    pub last_error: String,
}

impl Default for AccountHealth {
    fn default() -> Self {
        Self {
            auth: AuthState::Valid,
            reach: Reachability::Healthy,
            full: false,
            failures: 0,
            next_probe_at_ms: None,
            out_since_ms: None,
            last_ok_at_ms: None,
            last_failure_at_ms: None,
            last_error: String::new(),
        }
    }
}

impl AccountHealth {
    /// Whether existing objects can be asked for.
    pub fn readable(&self) -> bool {
        self.auth == AuthState::Valid && self.reach.is_open()
    }

    /// Whether the account can take new objects.
    pub fn writable(&self) -> bool {
        self.readable() && !self.full
    }

    /// Why the account cannot be used at all, in words; `None` while it can
    /// be read.
    pub fn problem(&self) -> Option<String> {
        let auth = match self.auth {
            AuthState::Valid => None,
            AuthState::Expired => Some("login required"),
            AuthState::Blocked if self.last_error == BackendError::IdentityMismatch.to_string() => {
                Some("its credential belongs to another provider account; log in again")
            }
            AuthState::Blocked => Some("blocked by the provider; check it there"),
        };
        let reach = match self.reach {
            Reachability::Healthy | Reachability::Suspect => None,
            Reachability::RateLimited => Some("rate limited"),
            Reachability::Unavailable => Some("does not answer"),
        };
        match (auth, reach) {
            (None, None) => None,
            (Some(one), None) | (None, Some(one)) => Some(one.to_owned()),
            (Some(auth), Some(reach)) => Some(format!("{auth}; {reach}")),
        }
    }

    /// What the guard answers instead of asking the account.
    fn refusal(&self, now: i64) -> Option<BackendError> {
        match (self.auth, self.reach) {
            (AuthState::Blocked, _) => Some(BackendError::Blocked),
            (AuthState::Expired, _) => Some(BackendError::AuthExpired),
            (_, Reachability::RateLimited) => Some(BackendError::RateLimited {
                retry_after: self
                    .next_probe_at_ms
                    .and_then(|at| u64::try_from(at - now).ok())
                    .map(Duration::from_millis),
            }),
            (_, Reachability::Unavailable) => Some(BackendError::Unavailable),
            _ => None,
        }
    }
}

/// What an outcome says about the account, whatever it says about an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    /// The account answered.
    Answered,
    /// It answered that it has no room.
    Full,
    AuthExpired,
    Blocked,
    RateLimited(Option<Duration>),
    Down,
    /// The caller's own fault or I/O.
    Nothing,
}

fn signal<T>(result: &Result<T, BackendError>) -> Signal {
    let Err(error) = result else {
        return Signal::Answered;
    };
    match error {
        BackendError::NotFound
        | BackendError::AlreadyExists
        | BackendError::ObjectTooLarge { .. }
        | BackendError::RangeNotSatisfiable { .. }
        | BackendError::Integrity(_) => Signal::Answered,
        BackendError::QuotaExceeded | BackendError::ObjectSlotsExhausted => Signal::Full,
        BackendError::AuthExpired => Signal::AuthExpired,
        BackendError::Blocked | BackendError::IdentityMismatch => Signal::Blocked,
        BackendError::RateLimited { retry_after } => Signal::RateLimited(*retry_after),
        BackendError::Unavailable
        | BackendError::UnknownOutcome
        | BackendError::TimedOut
        | BackendError::Io(_) => Signal::Down,
        // Including errors a later SDK version adds: no evidence.
        _ => Signal::Nothing,
    }
}

struct Slot {
    host: HostId,
    backend: Arc<dyn Backend>,
    health: AccountHealth,
    quota_at_ms: i64,
    /// Raised each time the backend is replaced.
    instance: u64,
}

/// What one [`Health::probe_due`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbeReport {
    pub probed: u64,
    /// Accounts that can be used again.
    pub recovered: Vec<AccountId>,
}

/// The health of every opened account of a run. Its mutex guards plain
/// in-memory state and is never held across an await.
pub struct Health {
    slots: Mutex<BTreeMap<AccountId, Slot>>,
    /// Rows of accounts not guarded yet.
    loaded: Mutex<HashMap<AccountId, AccountHealth>>,
    writer: SqlitePool,
    clock: Arc<dyn Clock>,
    wall: Arc<dyn WallClock>,
    options: HealthOptions,
    wake: Notify,
}

impl std::fmt::Debug for Health {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Health")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[derive(sqlx::FromRow)]
struct HealthRow {
    account_id: i64,
    auth: String,
    reach: String,
    is_full: bool,
    failures: i64,
    next_probe_at_ms: Option<i64>,
    out_since_ms: Option<i64>,
    last_ok_at_ms: Option<i64>,
    last_failure_at_ms: Option<i64>,
    last_error: String,
}

impl Health {
    /// Loads what earlier runs observed. `clock` times deadlines, `wall`
    /// the persisted schedule.
    pub async fn load(
        store: &MetadataStore,
        clock: Arc<dyn Clock>,
        wall: Arc<dyn WallClock>,
        options: HealthOptions,
    ) -> Result<Arc<Self>, RegistryError> {
        let rows: Vec<HealthRow> = in_transaction(
            store.reader(),
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok::<_, RegistryError>(
                    sqlx::query_as("SELECT * FROM account_health")
                        .fetch_all(&mut *conn)
                        .await?,
                )
            },
        )
        .await?;
        // A clock set back must not postpone a probe beyond its backoff.
        let latest = wall
            .unix_ms()
            .map(|now| now.saturating_add(MAX_RETRY_AFTER_MS));
        let mut loaded = HashMap::new();
        for row in rows {
            let corrupt = |what: &str| RegistryError::Corrupt(format!("account health: {what}"));
            loaded.insert(
                AccountId::new(row.account_id),
                AccountHealth {
                    auth: AuthState::parse(&row.auth).ok_or_else(|| corrupt("auth"))?,
                    reach: Reachability::parse(&row.reach).ok_or_else(|| corrupt("reach"))?,
                    full: row.is_full,
                    failures: u32::try_from(row.failures).map_err(|_| corrupt("failures"))?,
                    next_probe_at_ms: row
                        .next_probe_at_ms
                        .map(|at| latest.map_or(at, |latest| at.min(latest))),
                    out_since_ms: row.out_since_ms,
                    last_ok_at_ms: row.last_ok_at_ms,
                    last_failure_at_ms: row.last_failure_at_ms,
                    last_error: row.last_error,
                },
            );
        }
        Ok(Arc::new(Self {
            slots: Mutex::default(),
            loaded: Mutex::new(loaded),
            writer: store.writer().clone(),
            clock,
            wall,
            options,
            wake: Notify::new(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<AccountId, Slot>> {
        // A panic elsewhere cannot leave these plain values inconsistent.
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn now(&self) -> i64 {
        self.wall.unix_ms().unwrap_or(0)
    }

    /// Starts observing `account` through `backend`, and returns the backend
    /// everyone else uses. A backend that replaces an earlier one is asked
    /// soon if the account was out; what the earlier one still reports no
    /// longer counts.
    pub fn guard(
        self: &Arc<Self>,
        account: AccountId,
        host: HostId,
        backend: Arc<dyn Backend>,
    ) -> Arc<dyn Backend> {
        let earlier = self
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&account);
        let mut slots = self.lock();
        let (health, instance) = match slots.remove(&account) {
            Some(slot) => {
                let mut health = slot.health;
                if !health.readable() {
                    health.next_probe_at_ms = Some(self.now());
                    self.wake.notify_one();
                }
                (health, slot.instance + 1)
            }
            None => (earlier.unwrap_or_default(), 0),
        };
        slots.insert(
            account,
            Slot {
                host,
                backend: Arc::clone(&backend),
                health,
                quota_at_ms: 0,
                instance,
            },
        );
        Arc::new(Guarded {
            account,
            instance,
            inner: backend,
            health: Arc::clone(self),
        })
    }

    /// Stops observing `account`: it has no backend any more.
    pub(crate) fn forget(&self, account: AccountId) {
        if let Some(slot) = self.lock().remove(&account) {
            self.loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(account, slot.health);
        }
    }

    /// The health of an observed account.
    pub fn status(&self, account: AccountId) -> Option<AccountHealth> {
        self.lock().get(&account).map(|slot| slot.health.clone())
    }

    /// The health of every observed account.
    pub fn statuses(&self) -> Vec<(AccountId, AccountHealth)> {
        let slots = self.lock();
        slots
            .iter()
            .map(|(&id, s)| (id, s.health.clone()))
            .collect()
    }

    /// Whether `account` may be read now; true for one not observed.
    pub fn readable(&self, account: AccountId) -> bool {
        self.lock()
            .get(&account)
            .is_none_or(|slot| slot.health.readable())
    }

    /// Whether `account` may get new objects now; true for one not observed.
    pub fn writable(&self, account: AccountId) -> bool {
        self.lock()
            .get(&account)
            .is_none_or(|slot| slot.health.writable())
    }

    /// The delay before the probe after `failures` failures: doubling,
    /// capped, and then shortened by up to half at random, so accounts that
    /// failed together do not come back together.
    fn backoff_ms(&self, failures: u32) -> i64 {
        let step = failures
            .saturating_sub(self.options.failures_to_open)
            .min(20);
        let full = millis(self.options.min_backoff)
            .saturating_mul(1 << step)
            .min(millis(self.options.max_backoff));
        let mut raw = [0u8; 4];
        // Without randomness the delay is just not jittered.
        let random = getrandom::fill(&mut raw).map_or(0, |()| i64::from(u32::from_le_bytes(raw)));
        full - random % (full / 2 + 1)
    }

    /// Updates `account` from one outcome. Returns whether its state (not
    /// just a time or a count) changed.
    fn apply(
        &self,
        (account, instance): (AccountId, u64),
        signal: Signal,
        error: &str,
        probe: bool,
    ) -> bool {
        let now = self.now();
        let mut slots = self.lock();
        let Some(slot) = slots.get_mut(&account).filter(|s| s.instance == instance) else {
            return false;
        };
        let h = &mut slot.health;
        let before = h.clone();
        // An operation sent before the account went out reports late. It
        // neither ends the outage nor lengthens it.
        let late = !h.readable() && !probe;
        match signal {
            Signal::Nothing => return false,
            Signal::Answered | Signal::Full => {
                if signal == Signal::Full {
                    h.full = true;
                }
                h.last_ok_at_ms = Some(now);
                if probe {
                    // `check` says little about transfers: the failure count
                    // stays, so the next failed one opens a longer outage.
                    h.auth = AuthState::Valid;
                    h.reach = Reachability::Healthy;
                } else if !late {
                    h.failures = 0;
                    h.reach = Reachability::Healthy;
                }
            }
            _ if late => {}
            _ => {
                h.last_failure_at_ms = Some(now);
                h.last_error = error.to_owned();
                h.failures = h.failures.saturating_add(1);
                match signal {
                    Signal::AuthExpired => {
                        h.auth = AuthState::Expired;
                        h.next_probe_at_ms = Some(now + millis(self.options.max_backoff));
                    }
                    Signal::Blocked => {
                        h.auth = AuthState::Blocked;
                        h.next_probe_at_ms = None;
                    }
                    Signal::RateLimited(after) => {
                        h.reach = Reachability::RateLimited;
                        let after = after.map_or(0, millis).min(MAX_RETRY_AFTER_MS);
                        h.next_probe_at_ms = Some(now + after.max(self.backoff_ms(h.failures)));
                    }
                    _ if h.failures >= self.options.failures_to_open || probe => {
                        h.reach = Reachability::Unavailable;
                        h.next_probe_at_ms = Some(now + self.backoff_ms(h.failures));
                    }
                    _ => h.reach = Reachability::Suspect,
                }
            }
        }
        if h.readable() {
            h.next_probe_at_ms = None;
            h.out_since_ms = None;
        } else if h.out_since_ms.is_none() {
            h.out_since_ms = Some(now);
        }
        let changed = (
            before.auth,
            before.reach,
            before.full,
            before.next_probe_at_ms,
        ) != (h.auth, h.reach, h.full, h.next_probe_at_ms);
        drop(slots);
        if changed {
            self.wake.notify_one();
        }
        changed
    }

    fn set_full(&self, account: AccountId, quota: &Quota) -> bool {
        let now = self.now();
        let full = [quota.bytes, quota.objects]
            .iter()
            .any(|usage| usage.free() == Limit::Finite(0));
        match self.lock().get_mut(&account) {
            Some(slot) => {
                slot.quota_at_ms = now;
                std::mem::replace(&mut slot.health.full, full) != full
            }
            None => false,
        }
    }

    /// Stores the account's present health. It is read inside the write
    /// transaction, so the last one written is the latest.
    async fn persist(&self, account: AccountId) -> Result<(), RegistryError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let Some(h) = self.status(account) else {
                    return Ok(());
                };
                sqlx::query(
                    "INSERT OR REPLACE INTO account_health (account_id, auth, reach, is_full, \
                     failures, next_probe_at_ms, out_since_ms, last_ok_at_ms, \
                     last_failure_at_ms, last_error) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(account.get())
                .bind(h.auth.as_str())
                .bind(h.reach.as_str())
                .bind(h.full)
                .bind(i64::from(h.failures))
                .bind(h.next_probe_at_ms)
                .bind(h.out_since_ms)
                .bind(h.last_ok_at_ms)
                .bind(h.last_failure_at_ms)
                .bind(&h.last_error)
                .execute(&mut *conn)
                .await?;
                Ok(())
            },
        )
        .await
    }

    async fn observe<T>(
        &self,
        (account, instance): (AccountId, u64),
        result: &Result<T, BackendError>,
        probe: bool,
    ) {
        let error = result.as_ref().err().map(ToString::to_string);
        if self.apply(
            (account, instance),
            signal(result),
            error.as_deref().unwrap_or(""),
            probe,
        ) {
            // The state in memory decides; a row that could not be written
            // is written at the next change.
            let _ = self.persist(account).await;
        }
    }

    /// `operation`, or [`BackendError::TimedOut`] after `limit`.
    async fn within<T>(
        &self,
        limit: Duration,
        operation: BoxFuture<'_, Result<T, BackendError>>,
    ) -> Result<T, BackendError> {
        tokio::select! {
            biased;
            result = operation => result,
            () = self.clock.sleep(limit) => Err(BackendError::TimedOut),
        }
    }

    fn transfer_deadline(&self, len: u64) -> Duration {
        self.options.request_deadline
            + Duration::from_secs(len / self.options.min_bytes_per_sec.max(1))
    }

    fn current(&self, account: AccountId) -> Option<(Arc<dyn Backend>, u64)> {
        self.lock()
            .get(&account)
            .map(|slot| (Arc::clone(&slot.backend), slot.instance))
    }

    /// Asks `account` now, whatever its backoff, and updates its health: the
    /// owner's check. Returns `None` for an account not observed.
    pub async fn check(&self, account: AccountId) -> Option<Result<(), BackendError>> {
        let (backend, instance) = self.current(account)?;
        let result = self
            .within(self.options.request_deadline, backend.check())
            .await;
        self.observe((account, instance), &result, true).await;
        Some(result)
    }

    /// Probes the accounts whose delay has passed and reads the quota of
    /// full ones again. While every reachable-by-login account of a host is
    /// unavailable, the host is out: one account is asked for all of them,
    /// and the others wait for its answer.
    pub async fn probe_due(&self) -> ProbeReport {
        let mut report = ProbeReport::default();
        // The second round asks the rest of a host that has just answered.
        for _ in 0..2 {
            let due = self.due();
            if due.is_empty() {
                break;
            }
            let results: Vec<(AccountId, bool)> = stream::iter(due)
                .map(|account| async move {
                    let _ = self.check(account).await;
                    (account, self.readable(account))
                })
                .buffer_unordered(PARALLEL_PROBES)
                .collect()
                .await;
            for (account, recovered) in results {
                report.probed += 1;
                self.settle_host(account, recovered);
                if recovered {
                    report.recovered.push(account);
                }
            }
        }
        for account in self.stale_full() {
            if let Some((backend, instance)) = self.current(account) {
                let result = self
                    .within(self.options.request_deadline, backend.quota())
                    .await;
                self.observe_quota((account, instance), &backend.capabilities(), &result)
                    .await;
            }
        }
        report
    }

    /// Accounts to probe now; of a host that is out, only the first due.
    fn due(&self) -> Vec<AccountId> {
        let now = self.now();
        let slots = self.lock();
        let mut due = Vec::new();
        let mut out: BTreeMap<HostId, (i64, AccountId)> = BTreeMap::new();
        for (&account, slot) in slots.iter() {
            let Some(at) = slot.health.next_probe_at_ms else {
                continue;
            };
            if slot.health.reach == Reachability::Unavailable && host_out(&slots, slot.host) {
                let first = out.entry(slot.host).or_insert((at, account));
                *first = (*first).min((at, account));
            } else if at <= now {
                due.push(account);
            }
        }
        due.extend(
            out.into_values()
                .filter(|(at, _)| *at <= now)
                .map(|(_, account)| account),
        );
        due
    }

    /// After a probe on a host that is out: the others wait as long as the
    /// one that was asked, or are due at once if it answered.
    fn settle_host(&self, probed: AccountId, recovered: bool) {
        let now = self.now();
        let mut slots = self.lock();
        let Some((host, next)) = slots
            .get(&probed)
            .map(|slot| (slot.host, slot.health.next_probe_at_ms))
        else {
            return;
        };
        if !recovered && !host_out(&slots, host) {
            return;
        }
        for (&account, slot) in slots.iter_mut() {
            if account == probed
                || slot.host != host
                || slot.health.reach != Reachability::Unavailable
                || slot.health.auth != AuthState::Valid
            {
                continue;
            }
            slot.health.next_probe_at_ms = match (recovered, next) {
                (true, _) => Some(now),
                (false, Some(next)) => slot.health.next_probe_at_ms.map(|at| at.max(next)),
                (false, None) => slot.health.next_probe_at_ms,
            };
        }
    }

    fn stale_full(&self) -> Vec<AccountId> {
        let before = self.now() - millis(self.options.quota_refresh);
        self.lock()
            .iter()
            .filter(|(_, s)| s.health.full && s.health.readable() && s.quota_at_ms <= before)
            .map(|(&account, _)| account)
            .collect()
    }

    /// Learns from a quota answer: the health, and the capacity that
    /// placement plans with.
    async fn observe_quota(
        &self,
        (account, instance): (AccountId, u64),
        capabilities: &Capabilities,
        result: &Result<Quota, BackendError>,
    ) {
        self.observe((account, instance), result, false).await;
        let Ok(quota) = result else { return };
        if self.set_full(account, quota) {
            let _ = self.persist(account).await;
        }
        let ledger = crate::storage::placement::CapacityLedger::from_writer(&self.writer);
        // An older observation stays valid if this one cannot be stored.
        let _ = ledger.record(account, quota, capabilities).await;
    }

    /// Waits until a probe is due or an account's state changed.
    pub async fn wait(&self) {
        let now = self.now();
        let next = self
            .lock()
            .values()
            .filter_map(|slot| slot.health.next_probe_at_ms)
            .min()
            .map_or(MAX_WAIT_MS, |at| (at - now).clamp(1_000, MAX_WAIT_MS));
        let sleep = self.clock.sleep(Duration::from_millis(next.unsigned_abs()));
        tokio::select! {
            () = sleep => {}
            () = self.wake.notified() => {}
        }
    }
}

/// Whether every account of `host` that is logged in is unavailable, and
/// there is more than one.
fn host_out(slots: &BTreeMap<AccountId, Slot>, host: HostId) -> bool {
    let mut accounts = slots
        .values()
        .filter(|s| s.host == host && s.health.auth == AuthState::Valid);
    let count = accounts.clone().count();
    count > 1 && accounts.all(|s| s.health.reach == Reachability::Unavailable)
}

/// A backend whose account is observed.
struct Guarded {
    account: AccountId,
    instance: u64,
    inner: Arc<dyn Backend>,
    health: Arc<Health>,
}

impl Guarded {
    async fn run<'a, T>(
        &'a self,
        limit: Duration,
        operation: impl FnOnce(&'a dyn Backend) -> BoxFuture<'a, Result<T, BackendError>>,
    ) -> Result<T, BackendError> {
        let refusal = self
            .health
            .status(self.account)
            .and_then(|h| h.refusal(self.health.now()));
        if let Some(refusal) = refusal {
            return Err(refusal);
        }
        let result = self
            .health
            .within(limit, operation(self.inner.as_ref()))
            .await;
        self.health
            .observe((self.account, self.instance), &result, false)
            .await;
        result
    }

    fn request(&self) -> Duration {
        self.health.options.request_deadline
    }
}

impl Backend for Guarded {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(self.run(self.request(), |b| b.check()))
    }

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>> {
        Box::pin(async move {
            let result = self.run(self.request(), |b| b.quota()).await;
            if let Ok(quota) = &result
                && self.health.set_full(self.account, quota)
            {
                let _ = self.health.persist(self.account).await;
            }
            result
        })
    }

    fn provider_account(&self) -> BoxFuture<'_, Result<Option<String>, BackendError>> {
        Box::pin(self.run(self.request(), |b| b.provider_account()))
    }

    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(self.run(self.health.transfer_deadline(len), move |b| {
            b.put(name, len, body)
        }))
    }

    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        let len = range.end.saturating_sub(range.start);
        Box::pin(self.run(self.health.transfer_deadline(len), move |b| {
            b.get(name, range, sink)
        }))
    }

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(self.run(self.request(), move |b| b.head(name)))
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        Box::pin(self.run(self.request(), move |b| b.list(prefix, cursor, limit)))
    }

    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(self.run(self.request(), move |b| b.delete(name)))
    }
}
