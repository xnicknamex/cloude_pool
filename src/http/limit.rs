//! Login rate limits (M2-3; ADR 0010 section 9): a token bucket per client
//! source and one for all sources together, charged before any password
//! hash runs.
//!
//! - **Sources** are peer addresses as the TCP connection reports them;
//!   forwarded headers are never read. An IPv4 address (also when mapped
//!   into IPv6) is one source; an IPv6 address counts by its /64 prefix,
//!   which one client usually controls whole.
//! - **No permanent lockout:** buckets refill continuously, so an attack
//!   delays the owner only while it lasts. Loopback sources skip the global
//!   bucket (still limited per source), so the operator of the machine can
//!   always sign in locally while a distributed attack drains it.
//! - **Charging:** an attempt takes one token from both buckets before the
//!   password is checked. Only a successful login or a hasher that refused
//!   the work gives the tokens back; a dropped or failed attempt keeps them.
//! - **Bounded state:** at most `max_sources` buckets are kept. A full
//!   bucket is the same as no bucket, so those are dropped first; when every
//!   one is in use, the one closest to full is dropped. Losing it returns at
//!   most one burst to that source, and the global bucket still holds.
//!
//! The state sits behind a mutex that is held only for arithmetic, never
//! across an await.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::clock::Clock;

/// Login rate-limit parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginLimits {
    /// Attempts one source may make at once after a quiet period.
    pub source_burst: u32,
    /// One more attempt per source becomes available after this time.
    pub source_interval: Duration,
    /// Attempts all non-loopback sources together may make at once.
    pub global_burst: u32,
    /// One more attempt overall becomes available after this time.
    pub global_interval: Duration,
    /// Source buckets kept at most.
    pub max_sources: usize,
}

impl Default for LoginLimits {
    /// 10 attempts, then one per 30 s, per source (120 an hour); 30, then
    /// one per 6 s, overall (600 an hour).
    fn default() -> Self {
        Self {
            source_burst: 10,
            source_interval: Duration::from_secs(30),
            global_burst: 30,
            global_interval: Duration::from_secs(6),
            max_sources: 4096,
        }
    }
}

/// The client address of a request, as the connection reported it. The
/// server inserts it into every request; a request without one (only
/// in-process tests) counts as a single unknown source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientAddr(pub std::net::SocketAddr);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    V4([u8; 4]),
    V6Prefix([u8; 8]),
    Unknown,
}

impl Source {
    fn of(addr: Option<IpAddr>) -> (Self, bool) {
        let Some(ip) = addr else {
            return (Self::Unknown, false);
        };
        let ip = ip.to_canonical();
        let source = match ip {
            IpAddr::V4(v4) => Self::V4(v4.octets()),
            IpAddr::V6(v6) => {
                let mut prefix = [0; 8];
                prefix.copy_from_slice(&v6.octets()[..8]);
                Self::V6Prefix(prefix)
            }
        };
        (source, ip.is_loopback())
    }
}

/// A token bucket as the time at which it is full again: each attempt
/// pushes that time one interval further, and at most `burst` intervals
/// may lie ahead.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    full_at_ms: u64,
}

impl Bucket {
    /// Milliseconds until an attempt is allowed; 0 when it is now.
    fn wait_ms(self, now_ms: u64, burst: u32, interval_ms: u64) -> u64 {
        let after = self.full_at_ms.max(now_ms).saturating_add(interval_ms);
        let horizon = now_ms.saturating_add(interval_ms.saturating_mul(u64::from(burst)));
        after.saturating_sub(horizon)
    }

    fn take(&mut self, now_ms: u64, interval_ms: u64) {
        self.full_at_ms = self.full_at_ms.max(now_ms).saturating_add(interval_ms);
    }

    fn give_back(&mut self, interval_ms: u64) {
        self.full_at_ms = self.full_at_ms.saturating_sub(interval_ms);
    }
}

#[derive(Debug)]
struct State {
    global: Bucket,
    sources: HashMap<Source, Bucket>,
}

/// Shared login rate limiter; cheap to clone.
#[derive(Clone)]
pub struct LoginLimiter {
    limits: LoginLimits,
    clock: Arc<dyn Clock>,
    state: Arc<Mutex<State>>,
}

/// A refused attempt: try again after this long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limited {
    pub(crate) retry_after: Duration,
}

/// One charged attempt. Dropping it keeps the charge.
#[must_use = "an attempt is charged; call `succeeded` or `not_checked` when it was"]
pub(crate) struct Attempt {
    limiter: LoginLimiter,
    source: Source,
    global: bool,
}

impl Attempt {
    /// The credentials were correct: the attempt costs nothing.
    pub(crate) fn succeeded(self) {
        self.refund();
    }

    /// No password was checked (the hasher refused the work).
    pub(crate) fn not_checked(self) {
        self.refund();
    }

    fn refund(self) {
        let limits = self.limiter.limits;
        let mut state = self.limiter.lock();
        if self.global {
            state.global.give_back(ms(limits.global_interval));
        }
        if let Some(bucket) = state.sources.get_mut(&self.source) {
            bucket.give_back(ms(limits.source_interval));
        }
    }
}

fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl LoginLimiter {
    pub fn new(limits: LoginLimits, clock: Arc<dyn Clock>) -> Self {
        let limits = LoginLimits {
            source_burst: limits.source_burst.max(1),
            global_burst: limits.global_burst.max(1),
            max_sources: limits.max_sources.max(1),
            ..limits
        };
        Self {
            limits,
            clock,
            state: Arc::new(Mutex::new(State {
                global: Bucket { full_at_ms: 0 },
                sources: HashMap::new(),
            })),
        }
    }

    pub fn limits(&self) -> LoginLimits {
        self.limits
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // The state is plain numbers; a panic elsewhere cannot leave it
        // inconsistent, so a poisoned lock is still usable.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Charges one login attempt from `client`, or says how long to wait.
    /// Neither bucket is charged when either refuses.
    pub(crate) fn attempt(&self, client: Option<IpAddr>) -> Result<Attempt, Limited> {
        let LoginLimits {
            source_burst,
            source_interval,
            global_burst,
            global_interval,
            max_sources,
        } = self.limits;
        let (source_ms, global_ms) = (ms(source_interval), ms(global_interval));
        let (source, loopback) = Source::of(client);
        let global = !loopback;
        let now = self.clock.now_ms();
        let mut state = self.lock();
        let bucket = state
            .sources
            .get(&source)
            .copied()
            .unwrap_or(Bucket { full_at_ms: 0 });
        let mut wait = bucket.wait_ms(now, source_burst, source_ms);
        if global {
            wait = wait.max(state.global.wait_ms(now, global_burst, global_ms));
        }
        if wait > 0 {
            return Err(Limited {
                retry_after: Duration::from_millis(wait),
            });
        }
        if !state.sources.contains_key(&source) && state.sources.len() >= max_sources {
            state.sources.retain(|_, b| b.full_at_ms > now);
            if state.sources.len() >= max_sources
                && let Some(fullest) = state
                    .sources
                    .iter()
                    .min_by_key(|(_, b)| b.full_at_ms)
                    .map(|(s, _)| *s)
            {
                state.sources.remove(&fullest);
            }
        }
        let mut bucket = bucket;
        bucket.take(now, source_ms);
        state.sources.insert(source, bucket);
        if global {
            state.global.take(now, global_ms);
        }
        drop(state);
        Ok(Attempt {
            limiter: self.clone(),
            source,
            global,
        })
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.lock().sources.len()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;
    use crate::clock::FakeClock;

    const SEC: Duration = Duration::from_secs(1);

    fn limiter(limits: LoginLimits) -> (Arc<FakeClock>, LoginLimiter) {
        let clock = Arc::new(FakeClock::new(1_000_000));
        let limiter = LoginLimiter::new(limits, Arc::clone(&clock) as Arc<dyn Clock>);
        (clock, limiter)
    }

    fn v4(last: u8) -> Option<IpAddr> {
        Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, last)))
    }

    fn small() -> LoginLimits {
        LoginLimits {
            source_burst: 3,
            source_interval: Duration::from_secs(10),
            global_burst: 5,
            global_interval: Duration::from_secs(4),
            max_sources: 16,
        }
    }

    #[test]
    fn a_source_gets_its_burst_then_one_attempt_per_interval() {
        let (clock, limiter) = limiter(small());
        for _ in 0..3 {
            drop(limiter.attempt(v4(1)).unwrap());
        }
        let refused = limiter.attempt(v4(1)).err().unwrap();
        assert_eq!(refused.retry_after, Duration::from_secs(10));
        clock.advance(9 * SEC);
        assert_eq!(
            limiter.attempt(v4(1)).err().unwrap().retry_after,
            Duration::from_secs(1)
        );
        clock.advance(SEC);
        drop(limiter.attempt(v4(1)).unwrap());
        assert!(limiter.attempt(v4(1)).is_err());
        // A quiet period restores the whole burst, never more.
        clock.advance(3600 * SEC);
        for _ in 0..3 {
            drop(limiter.attempt(v4(1)).unwrap());
        }
        assert!(limiter.attempt(v4(1)).is_err());
    }

    #[test]
    fn successes_and_unchecked_attempts_cost_nothing() {
        let (_clock, limiter) = limiter(small());
        for _ in 0..20 {
            limiter.attempt(v4(1)).unwrap().succeeded();
            limiter.attempt(v4(1)).unwrap().not_checked();
        }
        for _ in 0..3 {
            drop(limiter.attempt(v4(1)).unwrap());
        }
        assert!(limiter.attempt(v4(1)).is_err());
    }

    #[test]
    fn the_global_bucket_limits_all_sources_but_loopback() {
        let (clock, limiter) = limiter(small());
        for i in 0..5 {
            drop(limiter.attempt(v4(i)).unwrap());
        }
        let refused = limiter.attempt(v4(99)).err().unwrap();
        assert_eq!(refused.retry_after, Duration::from_secs(4));
        // A refusal charges nothing: the fresh source still has its burst.
        clock.advance(4 * SEC);
        drop(limiter.attempt(v4(99)).unwrap());
        assert!(limiter.attempt(v4(100)).is_err());
        // The machine's own operator is never locked out by others.
        for ip in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            limiter.attempt(Some(ip)).unwrap().succeeded();
        }
        // ...but loopback has its own per-source bucket.
        for _ in 0..3 {
            drop(
                limiter
                    .attempt(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
                    .unwrap(),
            );
        }
        assert!(
            limiter
                .attempt(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
                .is_err()
        );
        // The unknown source is not loopback.
        assert!(limiter.attempt(None).is_err());
    }

    #[test]
    fn ipv6_counts_per_64_and_mapped_ipv4_is_ipv4() {
        let (_clock, limiter) = limiter(LoginLimits {
            global_burst: 100,
            ..small()
        });
        let a: Ipv6Addr = "2001:db8:1:2::1".parse().unwrap();
        let b: Ipv6Addr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let other: Ipv6Addr = "2001:db8:1:3::1".parse().unwrap();
        for ip in [a, b, a] {
            drop(limiter.attempt(Some(IpAddr::V6(ip))).unwrap());
        }
        assert!(limiter.attempt(Some(IpAddr::V6(b))).is_err());
        drop(limiter.attempt(Some(IpAddr::V6(other))).unwrap());

        let mapped = IpAddr::V6(Ipv4Addr::new(192, 0, 2, 7).to_ipv6_mapped());
        for _ in 0..3 {
            drop(limiter.attempt(mapped.into()).unwrap());
        }
        assert!(limiter.attempt(v4(7)).is_err());
    }

    #[test]
    fn tracked_sources_stay_bounded() {
        let (clock, limiter) = limiter(LoginLimits {
            global_burst: 10_000,
            global_interval: Duration::from_millis(1),
            ..small()
        });
        for i in 0..=255u8 {
            drop(limiter.attempt(v4(i)).unwrap());
            assert!(limiter.tracked() <= 16);
        }
        // Refilled buckets are dropped before any in use.
        clock.advance(60 * SEC);
        let newcomer = Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)));
        drop(limiter.attempt(newcomer).unwrap());
        assert_eq!(limiter.tracked(), 1);
    }

    #[test]
    fn degenerate_limits_still_allow_an_attempt() {
        let (_clock, limiter) = limiter(LoginLimits {
            source_burst: 0,
            global_burst: 0,
            max_sources: 0,
            ..small()
        });
        drop(limiter.attempt(v4(1)).unwrap());
        assert!(limiter.attempt(v4(1)).is_err());
    }
}
