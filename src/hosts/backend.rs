//! The storage-account contract every backend implements: localdisk now,
//! the deterministic fault wrapper for tests, real providers only at M8.
//!
//! Contract (tested by `tests/backend.rs` for every implementation):
//! - **Objects are immutable.** `put` creates a new object or fails with
//!   [`BackendError::AlreadyExists`]; it never overwrites.
//! - **Exact lengths.** `put` stores exactly `len` body bytes or nothing: a
//!   short or long body is an error and publishes no object. `get` writes
//!   exactly the requested range or fails; a range past the end is
//!   [`BackendError::RangeNotSatisfiable`], and a short read is
//!   [`BackendError::Integrity`]. Zero-filled or truncated data is never
//!   success. On any `get` error the sink holds an unusable partial prefix.
//! - **Bounded memory.** Bodies stream through fixed-size buffers; no
//!   operation holds a whole object in memory.
//! - **Cancellation is not an outcome.** Dropping a `put` future (including a
//!   caller's timeout) may or may not have published the object; callers
//!   reconcile with `head` before retrying, as for
//!   [`BackendError::UnknownOutcome`]. Dropping never publishes a partial
//!   object.
//! - **Listings are evidence, not inventory.** Pages may be stale on real
//!   providers; an object missing from a listing is not proof of deletion.
//! - **Limits are explicit.** [`Limit::Unknown`] is never treated as
//!   unlimited; [`Limit::Unlimited`] requires verified evidence.
//!
//! Errors are normalized outcomes, not HTTP status codes.

use std::fmt;
use std::future::Future;
use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Streaming request body.
pub type Body<'a> = &'a mut (dyn AsyncRead + Send + Unpin);
/// Streaming response sink.
pub type Sink<'a> = &'a mut (dyn AsyncWrite + Send + Unpin);

/// Maximum entries per listing page.
pub const MAX_LIST_LIMIT: usize = 1000;
/// Maximum object name length in bytes.
pub const MAX_OBJECT_NAME_LEN: usize = 128;

/// A capacity or size limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// Not known. Never treated as unlimited.
    Unknown,
    Finite(u64),
    /// Verified to have no limit.
    Unlimited,
}

impl Limit {
    /// Whether `amount` is known to fit. Unknown limits never admit.
    pub fn admits(self, amount: u64) -> bool {
        match self {
            Self::Unknown => false,
            Self::Finite(limit) => amount <= limit,
            Self::Unlimited => true,
        }
    }
}

/// Usage of one resource against its limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub used: u64,
    pub limit: Limit,
}

impl Usage {
    pub fn free(&self) -> Limit {
        match self.limit {
            Limit::Finite(limit) => Limit::Finite(limit.saturating_sub(self.used)),
            other => other,
        }
    }
}

/// Bytes and object slots of an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quota {
    pub bytes: Usage,
    pub objects: Usage,
}

/// Static properties of a backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub max_object_bytes: Limit,
    /// Whether a listing reflects every completed put and delete at once.
    pub consistent_listing: bool,
}

/// Name of an object within one account: 1 to 128 bytes of `a-z`, `0-9`,
/// `.`, `_`, `-`, not starting with `.`. The pool chooses unique, immutable
/// names; the name is also the object's identity on localdisk.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectName(String);

impl ObjectName {
    pub fn new(name: impl Into<String>) -> Result<Self, BackendError> {
        let name = name.into();
        let valid = !name.is_empty()
            && name.len() <= MAX_OBJECT_NAME_LEN
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'));
        if valid {
            Ok(Self(name))
        } else {
            Err(BackendError::InvalidName(name))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectName({})", self.0)
    }
}

impl fmt::Display for ObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A stored object as the backend reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredObject {
    pub name: ObjectName,
    pub len: u64,
}

/// Opaque continuation token of a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListCursor(pub(crate) String);

/// One page of a listing, in a backend-defined stable order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListPage {
    pub objects: Vec<StoredObject>,
    /// `None` when this page ends the listing.
    pub next: Option<ListCursor>,
}

/// Normalized backend outcomes.
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("object not found")]
    NotFound,
    #[error("object already exists")]
    AlreadyExists,
    #[error("invalid object name {0:?}")]
    InvalidName(String),
    #[error("invalid request: {0}")]
    InvalidRequest(&'static str),
    #[error("account authentication expired")]
    AuthExpired,
    #[error("account blocked; manual action required")]
    Blocked,
    #[error("rate limited (retry after {retry_after:?})")]
    RateLimited { retry_after: Option<Duration> },
    #[error("account temporarily unavailable")]
    Unavailable,
    #[error("account byte quota exhausted")]
    QuotaExceeded,
    #[error("account object slots exhausted")]
    ObjectSlotsExhausted,
    #[error("object of {len} bytes exceeds the limit of {limit} bytes")]
    ObjectTooLarge { len: u64, limit: u64 },
    #[error("range ends past the object's {object_len} bytes")]
    RangeNotSatisfiable { object_len: u64 },
    #[error("stored object failed an integrity check: {0}")]
    Integrity(&'static str),
    #[error("body ended after {got} of {expected} bytes")]
    BodyTooShort { expected: u64, got: u64 },
    #[error("body is longer than the declared {expected} bytes")]
    BodyTooLong { expected: u64 },
    #[error("the operation may or may not have taken effect")]
    UnknownOutcome,
    #[error("sink or body I/O: {0}")]
    Stream(#[source] io::Error),
    #[error("account storage I/O: {0}")]
    Io(#[source] io::Error),
}

impl BackendError {
    /// Temporary conditions worth retrying later with backoff. Everything
    /// else needs reconciliation, owner action, or a different request.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Unavailable | Self::RateLimited { .. } | Self::Io(_)
        )
    }
}

/// One storage account.
pub trait Backend: Send + Sync {
    fn capabilities(&self) -> Capabilities;

    /// Cheap reachability and authentication probe.
    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>>;

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>>;

    /// Creates `name` from exactly `len` bytes of `body`.
    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>>;

    /// Writes exactly the bytes `range` of `name` to `sink`.
    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>>;

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>>;

    /// Objects whose names start with `prefix`, after `cursor`, at most
    /// `limit` (1 to [`MAX_LIST_LIMIT`]).
    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>>;

    /// Deletes `name`; [`BackendError::NotFound`] if it does not exist.
    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>>;
}

/// Validates a ranged-read request against an object length.
pub(crate) fn check_range(range: &Range<u64>, object_len: u64) -> Result<(), BackendError> {
    if range.start > range.end {
        return Err(BackendError::InvalidRequest("range start is after its end"));
    }
    if range.end > object_len {
        return Err(BackendError::RangeNotSatisfiable { object_len });
    }
    Ok(())
}

pub(crate) fn check_list_limit(limit: usize) -> Result<(), BackendError> {
    if (1..=MAX_LIST_LIMIT).contains(&limit) {
        Ok(())
    } else {
        Err(BackendError::InvalidRequest("list limit must be 1 to 1000"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_names_are_restricted() {
        for good in ["a", "v42-s0-i3.shard", "0", "a_b-c.d", &"x".repeat(128)] {
            assert!(ObjectName::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            ".staging",
            "A",
            "a/b",
            "a b",
            "ä",
            "..",
            &"x".repeat(129),
        ] {
            assert!(
                matches!(ObjectName::new(bad), Err(BackendError::InvalidName(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn unknown_limits_never_admit() {
        assert!(!Limit::Unknown.admits(0));
        assert!(Limit::Finite(10).admits(10));
        assert!(!Limit::Finite(10).admits(11));
        assert!(Limit::Unlimited.admits(u64::MAX));
        let usage = Usage {
            used: 12,
            limit: Limit::Finite(10),
        };
        assert_eq!(usage.free(), Limit::Finite(0));
        let unknown = Usage {
            used: 12,
            limit: Limit::Unknown,
        };
        assert_eq!(unknown.free(), Limit::Unknown);
    }

    #[test]
    fn ranges_are_checked_against_the_object() {
        assert!(check_range(&(0..10), 10).is_ok());
        assert!(check_range(&(10..10), 10).is_ok());
        assert!(matches!(
            check_range(&(5..11), 10),
            Err(BackendError::RangeNotSatisfiable { object_len: 10 })
        ));
        assert!(matches!(
            check_range(&(11..11), 10),
            Err(BackendError::RangeNotSatisfiable { object_len: 10 })
        ));
        #[allow(clippy::reversed_empty_ranges)]
        let backwards = 6..5;
        assert!(matches!(
            check_range(&backwards, 10),
            Err(BackendError::InvalidRequest(_))
        ));
    }
}
