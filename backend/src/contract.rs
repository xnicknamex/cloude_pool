//! The reusable contract suite (feature `contract`; ADR 0012 section 6.5).
//!
//! [`run`] checks one backend on an empty account of its own and panics
//! with a description of the first violation, so a plugin calls it from a
//! test:
//!
//! ```ignore
//! #[tokio::test]
//! async fn meets_the_contract() {
//!     let backend = open_a_dedicated_empty_test_account().await;
//!     cloude_pool_backend::contract::run(&backend).await;
//! }
//! ```
//!
//! It checks exact round trips, ranges and range errors, G1 for absent
//! objects, immutability, that short and long bodies publish nothing (G2),
//! bounded buffers, pagination and limits, that a dropped put publishes no
//! partial object, that a reported provider account is stable, and G6. G3 and G5 are asserted only where the backend
//! claims them; otherwise the suite waits up to [`SETTLE`] for objects and
//! listings to appear. G4 needs an ambiguous put, which only fault
//! injection can produce, so `run` does not check it: a plugin with a
//! fault hook calls [`settled_put_absence`] as well. Exact quota
//! accounting is a localdisk property, not part of the contract. The suite
//! deletes every object it created.

use std::collections::BTreeSet;
use std::future::{Future, poll_fn};
use std::io;
use std::ops::Range;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::backend::{
    Backend, BackendError, Capabilities, Limit, ListCursor, MAX_LIST_LIMIT, ObjectName,
    STREAM_BUFFER,
};

/// How long the suite waits for a backend without G3 or G5 to show a new
/// object or listing.
pub const SETTLE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);
/// The largest object the suite stores.
pub const LARGEST_OBJECT: u64 = 1 << 20;
const MAX_PAGES: usize = 10_000;

fn name(s: &str) -> ObjectName {
    match ObjectName::new(s) {
        Ok(name) => name,
        Err(e) => panic!("suite object name {s:?}: {e}"),
    }
}

fn data(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// Body that records the largest read buffer it was offered.
struct TrackingReader {
    data: Vec<u8>,
    pos: usize,
    max_request: usize,
}

impl AsyncRead for TrackingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.max_request = self.max_request.max(buf.remaining());
        let n = buf.remaining().min(self.data.len() - self.pos);
        let start = self.pos;
        buf.put_slice(&self.data[start..start + n]);
        self.pos += n;
        Poll::Ready(Ok(()))
    }
}

/// Sink that records the largest single write.
#[derive(Default)]
struct TrackingWriter {
    out: Vec<u8>,
    max_write: usize,
}

impl AsyncWrite for TrackingWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.max_write = self.max_write.max(buf.len());
        self.out.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Body that yields its bytes, then raises `stalled` and never completes.
struct StallingReader {
    data: Vec<u8>,
    pos: usize,
    stalled: Arc<AtomicBool>,
}

impl AsyncRead for StallingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos == self.data.len() {
            self.stalled.store(true, Ordering::Release);
            return Poll::Pending;
        }
        let n = buf.remaining().min(self.data.len() - self.pos);
        let start = self.pos;
        buf.put_slice(&self.data[start..start + n]);
        self.pos += n;
        Poll::Ready(Ok(()))
    }
}

struct Suite<'b> {
    b: &'b dyn Backend,
    caps: Capabilities,
    created: BTreeSet<String>,
}

/// Runs the whole contract against `backend`, which must be a dedicated,
/// empty account accepting objects of [`LARGEST_OBJECT`] bytes.
pub async fn run(backend: &dyn Backend) {
    let caps = backend.capabilities();
    if let Limit::Finite(max) = caps.max_object_bytes {
        assert!(
            max >= LARGEST_OBJECT,
            "the suite needs an account accepting {LARGEST_OBJECT}-byte objects; this one allows {max}"
        );
    }
    let first = backend.list("", None, 1).await;
    match first {
        Ok(page) => assert!(
            page.objects.is_empty() && page.next.is_none(),
            "the suite needs an empty account; it lists {:?}",
            page.objects
        ),
        Err(e) => panic!("listing an empty account: {e:?}"),
    }
    if let Err(e) = backend.check().await {
        panic!("check on a healthy account: {e:?}");
    }
    if let Err(e) = backend.quota().await {
        panic!("quota on a healthy account: {e:?}");
    }
    let mut identities = Vec::new();
    for _ in 0..2 {
        match backend.provider_account().await {
            Ok(identity) => identities.push(identity),
            Err(e) => panic!("provider account of a healthy account: {e:?}"),
        }
    }
    assert!(
        identities[0] == identities[1] && identities[0].as_deref() != Some(""),
        "the provider account must be stable and not empty: {identities:?}"
    );
    let mut suite = Suite {
        b: backend,
        caps,
        created: BTreeSet::new(),
    };
    suite.round_trips_and_ranges().await;
    suite.absent_objects().await;
    suite.immutability().await;
    suite.wrong_lengths_publish_nothing().await;
    suite.bounded_buffers().await;
    suite.listings().await;
    suite.deletion().await;
    suite.dropped_put().await;
    suite.cleanup().await;
}

/// Checks G4 on a backend that claims [`Capabilities::settled_put_absence`]
/// and whose next put the caller has armed to fail with
/// [`BackendError::UnknownOutcome`] without storing anything. The account
/// must be empty, as for [`run`].
///
/// After the ambiguous put, `head` must report the object absent, and a
/// retry under the same name must then store it: the first attempt must not
/// appear later, neither as [`BackendError::AlreadyExists`] for the retry
/// nor as different bytes. This is what lets the pool retry instead of
/// leaving the shard unknown.
pub async fn settled_put_absence(backend: &dyn Backend) {
    let caps = backend.capabilities();
    assert!(
        caps.settled_put_absence,
        "settled_put_absence checks only a backend that claims it (G4)"
    );
    let target = name("ambiguous");
    let mut body: &[u8] = &[1];
    match backend.put(&target, 1, &mut body).await {
        Err(BackendError::UnknownOutcome) => {}
        other => panic!("the armed put should have failed with UnknownOutcome: {other:?}"),
    }
    match backend.head(&target).await {
        Err(BackendError::NotFound) => {}
        other => panic!("head after an ambiguous put that stored nothing: {other:?}"),
    }
    let mut suite = Suite {
        b: backend,
        caps,
        created: BTreeSet::new(),
    };
    suite.put("ambiguous", &[2]).await;
    assert!(
        suite.get_ok("ambiguous", 0..1).await == [2],
        "the retry's bytes were replaced by the ambiguous attempt's"
    );
    suite.cleanup().await;
}

impl Suite<'_> {
    async fn put(&mut self, n: &str, bytes: &[u8]) {
        let mut body = bytes;
        match self.b.put(&name(n), bytes.len() as u64, &mut body).await {
            Ok(stored) => {
                assert_eq!(stored.name.as_str(), n, "put reported another name");
                assert_eq!(stored.len, bytes.len() as u64, "put {n}: reported length");
            }
            Err(e) => panic!("put {n} of {} bytes: {e:?}", bytes.len()),
        }
        self.created.insert(n.to_owned());
        self.visible(n, bytes.len() as u64).await;
    }

    /// Waits until `head` finds `n` with `len` bytes: at once under G3.
    async fn visible(&self, n: &str, len: u64) {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            match self.b.head(&name(n)).await {
                Ok(found) => {
                    assert_eq!(found.len, len, "head {n}: length");
                    return;
                }
                Err(BackendError::NotFound) if !self.caps.read_after_write => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "{n} did not appear within {SETTLE:?} after its put"
                    );
                    tokio::time::sleep(POLL).await;
                }
                Err(e) => panic!(
                    "head {n} right after its put (read_after_write: {}): {e:?}",
                    self.caps.read_after_write
                ),
            }
        }
    }

    async fn get(&self, n: &str, range: Range<u64>) -> Result<Vec<u8>, BackendError> {
        let mut out = Vec::new();
        self.b.get(&name(n), range, &mut out).await.map(|()| out)
    }

    async fn get_ok(&self, n: &str, range: Range<u64>) -> Vec<u8> {
        match self.get(n, range.clone()).await {
            Ok(bytes) => bytes,
            Err(e) => panic!("get {n} {range:?}: {e:?}"),
        }
    }

    async fn round_trips_and_ranges(&mut self) {
        let big_len = 3 * STREAM_BUFFER + 17;
        for (n, len) in [("rt-empty", 0usize), ("rt-one", 1), ("rt-big", big_len)] {
            let bytes = data(len, 1);
            self.put(n, &bytes).await;
            assert!(
                self.get_ok(n, 0..len as u64).await == bytes,
                "{n}: the bytes read back differ"
            );
        }
        let bytes = data(big_len, 1);
        let len = big_len as u64;
        for range in [0..len, len..len, 0..0, 5..6, 100..70_000, len - 1..len] {
            let got = self.get_ok("rt-big", range.clone()).await;
            assert!(
                got == bytes[range.start as usize..range.end as usize],
                "rt-big {range:?}: wrong bytes"
            );
        }
        for range in [0..len + 1, len + 1..len + 1, len..len + 5] {
            match self.get("rt-big", range.clone()).await {
                Err(BackendError::RangeNotSatisfiable { object_len }) if object_len == len => {}
                other => panic!("rt-big {range:?} past the end: {other:?}"),
            }
        }
        #[allow(clippy::reversed_empty_ranges)]
        let backwards = 6..5;
        match self.get("rt-big", backwards).await {
            Err(BackendError::InvalidRequest(_)) => {}
            other => panic!("reversed range: {other:?}"),
        }
    }

    /// G1 on objects that never existed.
    async fn absent_objects(&self) {
        let absent = name("never-stored");
        match self.get("never-stored", 0..0).await {
            Err(BackendError::NotFound) => {}
            other => panic!("get of an absent object: {other:?}"),
        }
        match self.b.head(&absent).await {
            Err(BackendError::NotFound) => {}
            other => panic!("head of an absent object: {other:?}"),
        }
        match self.b.delete(&absent).await {
            Err(BackendError::NotFound) => {}
            other => panic!("delete of an absent object: {other:?}"),
        }
    }

    async fn immutability(&self) {
        let mut body: &[u8] = &[9, 9];
        match self.b.put(&name("rt-one"), 2, &mut body).await {
            Err(BackendError::AlreadyExists) => {}
            other => panic!("put over an existing object: {other:?}"),
        }
        assert!(
            self.get_ok("rt-one", 0..1).await == data(1, 1),
            "an object changed after a refused put"
        );
        match self.b.head(&name("rt-one")).await {
            Ok(found) if found.len == 1 => {}
            other => panic!("head after a refused overwrite: {other:?}"),
        }
    }

    /// G2: a short or long body is a final error and publishes nothing.
    async fn wrong_lengths_publish_nothing(&mut self) {
        let mut short: &[u8] = &[1, 2, 3];
        match self.b.put(&name("len-short"), 4, &mut short).await {
            Err(BackendError::BodyTooShort {
                expected: 4,
                got: 3,
            }) => {}
            other => panic!("put of a short body: {other:?}"),
        }
        let mut long: &[u8] = &[1, 2, 3, 4, 5];
        match self.b.put(&name("len-long"), 4, &mut long).await {
            Err(BackendError::BodyTooLong { expected: 4 }) => {}
            other => panic!("put of a long body: {other:?}"),
        }
        for n in ["len-short", "len-long"] {
            match self.b.head(&name(n)).await {
                Err(BackendError::NotFound) => {}
                other => panic!("head after a refused {n} body: {other:?}"),
            }
            self.put(n, &[7; 4]).await;
            assert!(self.get_ok(n, 0..4).await == [7; 4], "{n}: wrong bytes");
        }
    }

    async fn bounded_buffers(&mut self) {
        let len = LARGEST_OBJECT as usize;
        let mut body = TrackingReader {
            data: data(len, 3),
            pos: 0,
            max_request: 0,
        };
        if let Err(e) = self
            .b
            .put(&name("streamed"), LARGEST_OBJECT, &mut body)
            .await
        {
            panic!("put of a streamed body: {e:?}");
        }
        self.created.insert("streamed".into());
        assert!(
            body.max_request <= STREAM_BUFFER,
            "put offered a {}-byte read buffer; the bound is {STREAM_BUFFER}",
            body.max_request
        );
        self.visible("streamed", LARGEST_OBJECT).await;
        let mut sink = TrackingWriter::default();
        if let Err(e) = self
            .b
            .get(&name("streamed"), 0..LARGEST_OBJECT, &mut sink)
            .await
        {
            panic!("get of a streamed object: {e:?}");
        }
        assert!(
            sink.max_write <= STREAM_BUFFER,
            "get wrote {} bytes at once; the bound is {STREAM_BUFFER}",
            sink.max_write
        );
        assert!(sink.out == data(len, 3), "streamed: wrong bytes");
    }

    /// Every name under `prefix`, checking page bounds, prefixes, and
    /// duplicates. Returns the names in listing order and the page count.
    async fn list_all(&self, prefix: &str, limit: usize) -> (Vec<String>, usize) {
        let mut names = Vec::new();
        let mut cursor: Option<ListCursor> = None;
        for pages in 1..=MAX_PAGES {
            let page = match self.b.list(prefix, cursor.as_ref(), limit).await {
                Ok(page) => page,
                Err(e) => panic!("list {prefix:?} limit {limit}: {e:?}"),
            };
            assert!(
                page.objects.len() <= limit,
                "a page of {} entries exceeds the limit {limit}",
                page.objects.len()
            );
            for object in &page.objects {
                let n = object.name.as_str();
                assert!(n.starts_with(prefix), "{n} listed under {prefix:?}");
                assert!(!names.iter().any(|seen| seen == n), "{n} listed twice");
                names.push(n.to_owned());
            }
            match page.next {
                Some(next) => cursor = Some(next),
                None => return (names, pages),
            }
        }
        panic!("listing {prefix:?} did not end within {MAX_PAGES} pages");
    }

    /// Waits until the listing of `prefix` holds exactly `expected`: at
    /// once under G5. Returns the page count.
    async fn listed(&self, prefix: &str, limit: usize, expected: &[String]) -> usize {
        let want: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let (names, pages) = self.list_all(prefix, limit).await;
            let got: BTreeSet<&str> = names.iter().map(String::as_str).collect();
            if got == want {
                return pages;
            }
            assert!(
                !self.caps.consistent_listing && tokio::time::Instant::now() < deadline,
                "listing {prefix:?} (consistent_listing: {}): got {got:?}, want {want:?}",
                self.caps.consistent_listing
            );
            tokio::time::sleep(POLL).await;
        }
    }

    async fn listings(&mut self) {
        let a: Vec<String> = (0..7).map(|i| format!("list-a-{i}")).collect();
        for (i, n) in a.iter().enumerate() {
            self.put(n, &[i as u8]).await;
        }
        self.put("list-b-0", &[0]).await;
        let pages = self.listed("list-a-", 3, &a).await;
        assert!(pages >= 3, "7 entries in {pages} pages of at most 3");
        let mut all = a.clone();
        all.push("list-b-0".into());
        self.listed("list-", MAX_LIST_LIMIT, &all).await;
        self.listed("list-b", 1, &["list-b-0".into()]).await;
        self.listed("nothing", 5, &[]).await;
        for bad in [0, MAX_LIST_LIMIT + 1] {
            match self.b.list("", None, bad).await {
                Err(BackendError::InvalidRequest(_)) => {}
                other => panic!("list limit {bad}: {other:?}"),
            }
        }
    }

    /// G6: a delete is visible to `head` at once.
    async fn deletion(&mut self) {
        self.put("deleted", &[0; 1000]).await;
        if let Err(e) = self.b.delete(&name("deleted")).await {
            panic!("delete: {e:?}");
        }
        self.created.remove("deleted");
        match self.b.head(&name("deleted")).await {
            Err(BackendError::NotFound) => {}
            other => panic!("head after delete: {other:?}"),
        }
        match self.get("deleted", 0..1).await {
            Err(BackendError::NotFound) => {}
            other => panic!("get after delete: {other:?}"),
        }
        match self.b.delete(&name("deleted")).await {
            Err(BackendError::NotFound) => {}
            other => panic!("second delete: {other:?}"),
        }
        let remaining: Vec<String> = Vec::new();
        self.listed("deleted", 10, &remaining).await;
    }

    /// A put dropped while its body stalls publishes nothing, and the name
    /// stays usable.
    async fn dropped_put(&mut self) {
        let stalled = Arc::new(AtomicBool::new(false));
        let mut body = StallingReader {
            data: data(100_000, 5),
            pos: 0,
            stalled: Arc::clone(&stalled),
        };
        let target = name("dropped");
        {
            let mut put = pin!(self.b.put(&target, 200_000, &mut body));
            let early = poll_fn(|cx| match put.as_mut().poll(cx) {
                Poll::Ready(result) => Poll::Ready(Some(result)),
                Poll::Pending if stalled.load(Ordering::Acquire) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            })
            .await;
            if let Some(result) = early {
                panic!("a put whose body stalled finished: {result:?}");
            }
        }
        match self.b.head(&target).await {
            Err(BackendError::NotFound) => {}
            other => panic!("head after a dropped put: {other:?}"),
        }
        self.put("dropped", &[1, 2, 3]).await;
    }

    async fn cleanup(&mut self) {
        for n in std::mem::take(&mut self.created) {
            if let Err(e) = self.b.delete(&name(&n)).await {
                panic!("delete {n} at cleanup: {e:?}");
            }
        }
        self.listed("", MAX_LIST_LIMIT, &[]).await;
        if let Err(e) = self.b.check().await {
            panic!("check at the end: {e:?}");
        }
    }
}
