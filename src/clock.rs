//! Time sources. Production code uses [`SystemClock`]; tests use
//! [`FakeClock`] so outages, retry-after windows, and latency are exercised
//! without real sleeps.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

/// Milliseconds since the Unix epoch, or `None` if the system clock is
/// before the epoch or out of range.
pub(crate) fn unix_now_ms() -> Option<i64> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(elapsed.as_millis()).ok()
}

pub type Sleep = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// A source of the current time and of timed waits.
pub trait Clock: Send + Sync {
    /// Milliseconds since an arbitrary fixed origin; never decreases.
    fn now_ms(&self) -> u64;
    /// Completes once `duration` has passed on this clock.
    fn sleep(&self, duration: Duration) -> Sleep;
}

/// Wall-clock time for persisted timestamps such as credential expiry.
/// Unlike [`Clock`], it may jump; callers compare it against stored times,
/// never measure intervals with it.
pub trait WallClock: Send + Sync {
    /// Milliseconds since the Unix epoch, or `None` if unavailable.
    fn unix_ms(&self) -> Option<i64>;
}

/// The UTC calendar date `(year, month, day)` of a Unix time in
/// milliseconds (proleptic Gregorian; Hinnant's days-to-civil algorithm).
pub fn utc_date(unix_ms: i64) -> (i64, u8, u8) {
    let z = unix_ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    // Both are in range by construction: day 1-31, month 1-12.
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// RFC 3339 UTC, e.g. `2026-12-08T10:15:30Z`.
pub(crate) fn iso_date(unix_ms: i64) -> String {
    let (year, month, day) = utc_date(unix_ms);
    let secs = unix_ms.div_euclid(1000).rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// `YYYY-MM-DD HH:MM UTC` for display.
pub fn utc_text(unix_ms: i64) -> String {
    let (year, month, day) = utc_date(unix_ms);
    let minutes = unix_ms.div_euclid(60_000).rem_euclid(24 * 60);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        minutes / 60,
        minutes % 60
    )
}

/// The operating system's wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemWallClock;

impl WallClock for SystemWallClock {
    fn unix_ms(&self) -> Option<i64> {
        unix_now_ms()
    }
}

/// Monotonic real time (Tokio's clock), with its origin at creation.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    origin: tokio::time::Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: tokio::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn sleep(&self, duration: Duration) -> Sleep {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Time that moves only when a test calls [`FakeClock::advance`]. Sleepers
/// wake when the clock reaches their deadline.
#[derive(Debug)]
pub struct FakeClock {
    now: watch::Sender<u64>,
}

impl FakeClock {
    pub fn new(start_ms: u64) -> Self {
        Self {
            now: watch::Sender::new(start_ms),
        }
    }

    pub fn advance(&self, by: Duration) {
        let by = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.now.send_modify(|now| *now = now.saturating_add(by));
    }
}

/// A fake clock started at a Unix time also serves as a fake wall clock.
impl WallClock for FakeClock {
    fn unix_ms(&self) -> Option<i64> {
        i64::try_from(self.now_ms()).ok()
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        *self.now.borrow()
    }

    fn sleep(&self, duration: Duration) -> Sleep {
        let by = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let deadline = self.now_ms().saturating_add(by);
        let mut now = self.now.subscribe();
        Box::pin(async move {
            // If the clock is dropped, time can never advance again; waking
            // is then the only way not to hang a test forever.
            let _ = now.wait_for(|t| *t >= deadline).await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fake_sleep_completes_only_when_the_clock_reaches_the_deadline() {
        let clock = FakeClock::new(1_000);
        let mut sleep = clock.sleep(Duration::from_millis(500));
        let poll = |s: &mut Sleep| {
            let waker = std::task::Waker::noop();
            s.as_mut()
                .poll(&mut std::task::Context::from_waker(waker))
                .is_ready()
        };
        assert!(!poll(&mut sleep));
        clock.advance(Duration::from_millis(499));
        assert!(!poll(&mut sleep));
        clock.advance(Duration::from_millis(1));
        assert!(poll(&mut sleep));
        assert_eq!(clock.now_ms(), 1_500);
        assert!(poll(&mut clock.sleep(Duration::ZERO)));
    }

    #[test]
    fn utc_dates_follow_the_calendar() {
        assert_eq!(utc_date(0), (1970, 1, 1));
        assert_eq!(utc_date(-1), (1969, 12, 31));
        assert_eq!(utc_date(951_782_400_000), (2000, 2, 29));
        assert_eq!(utc_date(1_800_000_000_000), (2027, 1, 15));
        assert_eq!(utc_date(4_107_542_400_000), (2100, 3, 1));
        assert_eq!(utc_text(1_800_000_000_000), "2027-01-15 08:00 UTC");
    }

    #[test]
    fn unix_time_is_available() {
        assert!(unix_now_ms().is_some_and(|ms| ms > 1_700_000_000_000));
    }
}
