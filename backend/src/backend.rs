//! The storage-account contract every backend implements.
//!
//! See the crate documentation for the rules and the guarantees G1-G6.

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

/// The largest buffer a backend may offer a body read or a sink write.
pub const STREAM_BUFFER: usize = 64 * 1024;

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
#[non_exhaustive]
pub struct Quota {
    pub bytes: Usage,
    pub objects: Usage,
}

impl Quota {
    pub const fn new(bytes: Usage, objects: Usage) -> Self {
        Self { bytes, objects }
    }
}

/// Properties of one opened account. They may differ between accounts of
/// one plugin. Every guarantee defaults to "not claimed"; a backend claims
/// only what it provides on every operation (crate documentation, G3-G5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Capabilities {
    pub max_object_bytes: Limit,
    /// G3: after `put` returns `Ok`, `head` and `get` find the object.
    pub read_after_write: bool,
    /// G4: after a put returned [`BackendError::UnknownOutcome`], a following
    /// `NotFound` from `head` proves that the attempt published nothing and
    /// never will.
    pub settled_put_absence: bool,
    /// G5: a listing reflects every completed put and delete at once. Evidence
    /// only; no correctness decision depends on it.
    pub consistent_listing: bool,
}

impl Capabilities {
    /// The given object size limit and no claimed guarantee.
    pub const fn new(max_object_bytes: Limit) -> Self {
        Self {
            max_object_bytes,
            read_after_write: false,
            settled_put_absence: false,
            consistent_listing: false,
        }
    }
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

/// Opaque continuation token of a listing, made and read only by the
/// backend that returned it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListCursor(String);

impl ListCursor {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One page of a listing, in a backend-defined stable order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListPage {
    pub objects: Vec<StoredObject>,
    /// `None` when this page ends the listing.
    pub next: Option<ListCursor>,
}

/// Normalized backend outcomes. New variants may be added in a minor
/// version; their classification lives in the methods below.
///
/// The server logs these errors as text. Their strings must carry no
/// secret, response body, or signed URL (ADR 0012 section 6).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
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
    /// The credential reaches another provider account than the confirmed
    /// one ([`OpenRequest::provider_account`](crate::OpenRequest)). Nothing
    /// was read or written there.
    #[error("the credential belongs to another provider account")]
    IdentityMismatch,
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
    /// The caller's deadline passed and the request was dropped, so nothing
    /// is known about its effect, and G4 does not apply. Made by the core;
    /// a plugin whose own request times out reports `Unavailable`, or
    /// `UnknownOutcome` for a put.
    #[error("the operation did not finish in time")]
    TimedOut,
    #[error("sink or body I/O: {0}")]
    Stream(#[source] io::Error),
    #[error("account storage I/O: {0}")]
    Io(#[source] io::Error),
}

impl BackendError {
    /// Temporary conditions worth retrying later with backoff. Everything
    /// else needs reconciliation, owner action, or a different request.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Unavailable | Self::RateLimited { .. } | Self::TimedOut | Self::Io(_) => true,
            Self::NotFound
            | Self::AlreadyExists
            | Self::InvalidName(_)
            | Self::InvalidRequest(_)
            | Self::AuthExpired
            | Self::Blocked
            | Self::IdentityMismatch
            | Self::QuotaExceeded
            | Self::ObjectSlotsExhausted
            | Self::ObjectTooLarge { .. }
            | Self::RangeNotSatisfiable { .. }
            | Self::Integrity(_)
            | Self::BodyTooShort { .. }
            | Self::BodyTooLong { .. }
            | Self::UnknownOutcome
            | Self::Stream(_) => false,
        }
    }

    /// Whether a failed `put` leaves an object under its name possible, so
    /// the caller must reconcile with `head` before concluding anything:
    /// [`Self::UnknownOutcome`] and [`Self::TimedOut`] (this attempt may
    /// have published, or for the latter may still do so) and
    /// [`Self::AlreadyExists`] (an earlier one did). Every other put error
    /// means this attempt published nothing and never will (G2).
    pub fn put_needs_reconciliation(&self) -> bool {
        match self {
            Self::UnknownOutcome | Self::TimedOut | Self::AlreadyExists => true,
            Self::NotFound
            | Self::InvalidName(_)
            | Self::InvalidRequest(_)
            | Self::AuthExpired
            | Self::Blocked
            | Self::IdentityMismatch
            | Self::RateLimited { .. }
            | Self::Unavailable
            | Self::QuotaExceeded
            | Self::ObjectSlotsExhausted
            | Self::ObjectTooLarge { .. }
            | Self::RangeNotSatisfiable { .. }
            | Self::Integrity(_)
            | Self::BodyTooShort { .. }
            | Self::BodyTooLong { .. }
            | Self::Stream(_)
            | Self::Io(_) => false,
        }
    }
}

/// One storage account.
pub trait Backend: Send + Sync {
    fn capabilities(&self) -> Capabilities;

    /// Cheap reachability and authentication probe.
    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>>;

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>>;

    /// The provider's own stable id of the authenticated account: the unit
    /// that shares quota, suspension, and outage. It never changes for one
    /// account and holds no secret. `None` if the provider has no such
    /// notion; required where
    /// [`PluginInfo::provider_account`](crate::PluginInfo::provider_account)
    /// is set.
    fn provider_account(&self) -> BoxFuture<'_, Result<Option<String>, BackendError>> {
        Box::pin(async { Ok(None) })
    }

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

/// Validates a ranged-read request against an object length: a reversed
/// range is [`BackendError::InvalidRequest`], one past the end
/// [`BackendError::RangeNotSatisfiable`].
pub fn check_range(range: &Range<u64>, object_len: u64) -> Result<(), BackendError> {
    if range.start > range.end {
        return Err(BackendError::InvalidRequest("range start is after its end"));
    }
    if range.end > object_len {
        return Err(BackendError::RangeNotSatisfiable { object_len });
    }
    Ok(())
}

/// Validates a listing page limit (1 to [`MAX_LIST_LIMIT`]).
pub fn check_list_limit(limit: usize) -> Result<(), BackendError> {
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
    fn errors_are_classified_for_retry_and_reconciliation() {
        let io = || io::Error::other("x");
        let all = [
            BackendError::NotFound,
            BackendError::AlreadyExists,
            BackendError::InvalidName("x".into()),
            BackendError::InvalidRequest("x"),
            BackendError::AuthExpired,
            BackendError::Blocked,
            BackendError::IdentityMismatch,
            BackendError::RateLimited { retry_after: None },
            BackendError::Unavailable,
            BackendError::QuotaExceeded,
            BackendError::ObjectSlotsExhausted,
            BackendError::ObjectTooLarge { len: 2, limit: 1 },
            BackendError::RangeNotSatisfiable { object_len: 1 },
            BackendError::Integrity("x"),
            BackendError::BodyTooShort {
                expected: 2,
                got: 1,
            },
            BackendError::BodyTooLong { expected: 1 },
            BackendError::UnknownOutcome,
            BackendError::TimedOut,
            BackendError::Stream(io()),
            BackendError::Io(io()),
        ];
        let retryable: Vec<String> = all
            .iter()
            .filter(|e| e.is_retryable())
            .map(|e| format!("{e:?}"))
            .collect();
        assert_eq!(
            retryable,
            [
                "RateLimited { retry_after: None }",
                "Unavailable",
                "TimedOut",
                r#"Io(Custom { kind: Other, error: "x" })"#
            ]
        );
        let reconcile: Vec<String> = all
            .iter()
            .filter(|e| e.put_needs_reconciliation())
            .map(|e| format!("{e:?}"))
            .collect();
        assert_eq!(reconcile, ["AlreadyExists", "UnknownOutcome", "TimedOut"]);
    }

    #[test]
    fn constructors_claim_nothing_and_cursors_round_trip() {
        let caps = Capabilities::new(Limit::Finite(5));
        assert_eq!(caps.max_object_bytes, Limit::Finite(5));
        assert!(!caps.read_after_write && !caps.settled_put_absence && !caps.consistent_listing);
        let usage = Usage {
            used: 1,
            limit: Limit::Unknown,
        };
        let quota = Quota::new(usage, Usage { used: 2, ..usage });
        assert_eq!((quota.bytes.used, quota.objects.used), (1, 2));
        assert_eq!(ListCursor::new("after-x").as_str(), "after-x");
        assert_eq!(check_list_limit(1).ok(), Some(()));
        assert_eq!(check_list_limit(MAX_LIST_LIMIT).ok(), Some(()));
        for bad in [0, MAX_LIST_LIMIT + 1] {
            assert!(matches!(
                check_list_limit(bad),
                Err(BackendError::InvalidRequest(_))
            ));
        }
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
