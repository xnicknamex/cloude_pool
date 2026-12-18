//! The SDK's contract suite run against localdisk and the fault wrapper,
//! backends with deliberate violations that the suite must catch, localdisk
//! limits, durability, and cancellation, and the deterministic fault wrapper.

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "common/consistency.rs"]
mod consistency;

use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use cloude_pool::clock::{Clock, FakeClock};
use cloude_pool::hosts::{
    Backend, BackendError, Body, BoxFuture, Capabilities, Condition, FaultyBackend, Limit,
    ListCursor, ListPage, LocalDisk, LocalDiskConfig, MAX_LIST_LIMIT, ObjectName, Quota,
    STREAM_BUFFER, Sink, StoredObject,
};
use cloude_pool_backend::contract;
use tokio::io::{AsyncRead, ReadBuf};

fn name(s: &str) -> ObjectName {
    ObjectName::new(s).unwrap()
}

fn data(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// Body that yields some bytes and then never completes.
struct StallingReader {
    data: Vec<u8>,
    pos: usize,
}

impl AsyncRead for StallingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos == self.data.len() {
            return Poll::Pending;
        }
        let n = buf.remaining().min(self.data.len() - self.pos);
        let start = self.pos;
        buf.put_slice(&self.data[start..start + n]);
        self.pos += n;
        Poll::Ready(Ok(()))
    }
}

/// Body that fails if it is read at all.
struct UntouchableReader;

impl AsyncRead for UntouchableReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::other("body must not be read")))
    }
}

async fn put(b: &dyn Backend, n: &str, bytes: &[u8]) -> Result<(), BackendError> {
    let mut body = bytes;
    b.put(&name(n), bytes.len() as u64, &mut body)
        .await
        .map(|_| ())
}

async fn get(b: &dyn Backend, n: &str, range: Range<u64>) -> Result<Vec<u8>, BackendError> {
    let mut out = Vec::new();
    b.get(&name(n), range, &mut out).await.map(|()| out)
}

async fn get_all(b: &dyn Backend, n: &str) -> Result<Vec<u8>, BackendError> {
    let len = b.head(&name(n)).await?.len;
    get(b, n, 0..len).await
}

async fn list_all(b: &dyn Backend, prefix: &str, limit: usize) -> (Vec<String>, usize) {
    let mut names = Vec::new();
    let mut pages = 0;
    let mut cursor = None;
    loop {
        let page = b.list(prefix, cursor.as_ref(), limit).await.unwrap();
        pages += 1;
        assert!(page.objects.len() <= limit);
        names.extend(page.objects.iter().map(|o| o.name.as_str().to_owned()));
        match page.next {
            Some(next) => cursor = Some(next),
            None => return (names, pages),
        }
    }
}

async fn local(dir: &tempfile::TempDir) -> LocalDisk {
    LocalDisk::open(LocalDiskConfig::new(dir.path()))
        .await
        .unwrap()
}

#[tokio::test]
async fn localdisk_meets_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    contract::run(&local(&dir).await).await;
}

#[tokio::test]
async fn the_fault_wrapper_without_faults_meets_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(0));
    let faulty = FaultyBackend::new(local(&dir).await, clock);
    assert_eq!(
        faulty.capabilities(),
        faulty.inner().capabilities(),
        "claims pass through"
    );
    contract::run(&faulty).await;
    // G4 needs an ambiguous put; the wrapper's fault makes one.
    faulty.faults().fail_puts_before_store(1);
    contract::settled_put_absence(&faulty).await;
}

/// The suite's paths for a backend that claims none of G3-G5.
#[tokio::test]
async fn a_backend_claiming_no_guarantees_meets_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(0));
    let faulty = FaultyBackend::new(local(&dir).await, clock);
    faulty
        .faults()
        .set_capabilities(Some(Capabilities::new(Limit::Unknown)));
    assert!(!faulty.capabilities().read_after_write);
    contract::run(&faulty).await;
    faulty.faults().set_capabilities(None);
    assert!(faulty.capabilities().settled_put_absence);
}

/// The suite's waiting paths on a backend that really is late: new objects
/// miss their first read, and listings lag behind each change.
#[tokio::test]
async fn the_suite_waits_for_delayed_reads_and_stale_listings() {
    use consistency::SimulatedConsistency;
    for (read_after_write, consistent_listing) in [(false, false), (false, true), (true, false)] {
        let dir = tempfile::tempdir().unwrap();
        let disk = local(&dir).await;
        let mut caps = disk.capabilities();
        caps.read_after_write = read_after_write;
        caps.consistent_listing = consistent_listing;
        let late = SimulatedConsistency::new(disk, caps);

        // The wrapper is late as claimed, then settles.
        put(&late, "probe", &[1]).await.unwrap();
        assert_eq!(
            matches!(late.head(&name("probe")).await, Err(BackendError::NotFound)),
            !read_after_write
        );
        assert_eq!(late.head(&name("probe")).await.unwrap().len, 1);
        assert_eq!(
            list_all(&late, "", 10).await.0.is_empty(),
            !consistent_listing
        );
        assert_eq!(list_all(&late, "", 10).await.0, ["probe"]);
        late.delete(&name("probe")).await.unwrap();

        contract::run(&late).await;
    }
}

#[tokio::test]
async fn localdisk_claims_read_after_write_settled_absence_and_consistent_listing() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = LocalDiskConfig::new(dir.path());
    config.max_object_bytes = Some(600);
    let caps = LocalDisk::open(config).await.unwrap().capabilities();
    assert_eq!(caps.max_object_bytes, Limit::Finite(600));
    assert!(caps.read_after_write && caps.settled_put_absence && caps.consistent_listing);
    assert_eq!(
        local(&dir).await.capabilities().max_object_bytes,
        Limit::Unknown
    );
}

/// Localdisk properties beyond the contract: exact usage accounting and
/// listing order and page sizes.
#[tokio::test]
async fn localdisk_counts_usage_exactly_and_lists_in_name_order() {
    let dir = tempfile::tempdir().unwrap();
    let b = local(&dir).await;
    for i in 0..7 {
        put(&b, &format!("list-a-{i}"), &[i]).await.unwrap();
    }
    put(&b, "list-b-0", &[0]).await.unwrap();
    let (names, pages) = list_all(&b, "list-a-", 3).await;
    assert_eq!(
        names,
        (0..7).map(|i| format!("list-a-{i}")).collect::<Vec<_>>()
    );
    assert_eq!(pages, 3);

    let before = b.quota().await.unwrap();
    put(&b, "counted", &[0; 1000]).await.unwrap();
    let after = b.quota().await.unwrap();
    assert_eq!(after.bytes.used, before.bytes.used + 1000);
    assert_eq!(after.objects.used, before.objects.used + 1);
    b.delete(&name("counted")).await.unwrap();
    assert_eq!(b.quota().await.unwrap(), before);
}

/// One deliberate contract violation of [`Broken`].
#[derive(Clone, Copy, Debug)]
enum Violation {
    /// `head` reports one byte more than stored.
    WrongHeadLength,
    /// `put` replaces an existing object.
    Overwrites,
    /// A short body is reported as a generic I/O error (G2 variant lost).
    ShortBodyAsIo,
    /// `put` reads the body into one large buffer.
    LargeReadBuffer,
    /// `delete` reports success and keeps the object (G6).
    LazyDelete,
    /// An absent object is reported as an outage (G1).
    AbsentAsUnavailable,
    /// Listing pages hold more than the limit.
    OversizedPages,
    /// Claims read-after-write but hides each new object from its first head.
    FalseReadAfterWrite,
    /// A body that stalls is published as far as it got.
    PublishesPartialBody,
    /// `get` writes a whole range to the sink at once.
    LargeWrites,
    /// Claims a consistent listing but omits each new object from the
    /// first listing after its put.
    StaleListing,
    /// `put` replies with one byte less than it stored.
    WrongPutReply,
    /// The provider account has a new id at each call.
    UnstableProviderAccount,
    EmptyProviderAccount,
}

/// Localdisk with one contract violation, to show the suite catches it.
struct Broken {
    inner: LocalDisk,
    violation: Violation,
    unseen: std::sync::Mutex<std::collections::HashSet<String>>,
    unlisted: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl Backend for Broken {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        self.inner.check()
    }

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>> {
        self.inner.quota()
    }

    fn provider_account(&self) -> BoxFuture<'_, Result<Option<String>, BackendError>> {
        Box::pin(async move {
            Ok(match self.violation {
                Violation::UnstableProviderAccount => {
                    let mut calls = self.unseen.lock().unwrap();
                    let id = format!("call-{}", calls.len());
                    calls.insert(id.clone());
                    Some(id)
                }
                Violation::EmptyProviderAccount => Some(String::new()),
                _ => None,
            })
        })
    }

    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(async move {
            use tokio::io::AsyncReadExt;
            self.unseen.lock().unwrap().insert(name.as_str().to_owned());
            self.unlisted
                .lock()
                .unwrap()
                .insert(name.as_str().to_owned());
            match self.violation {
                Violation::WrongPutReply => {
                    let mut stored = self.inner.put(name, len, body).await?;
                    stored.len = stored.len.saturating_sub(1);
                    Ok(stored)
                }
                Violation::Overwrites if self.inner.head(name).await.is_ok() => {
                    self.inner.delete(name).await?;
                    self.inner.put(name, len, body).await
                }
                Violation::ShortBodyAsIo => match self.inner.put(name, len, body).await {
                    Err(BackendError::BodyTooShort { .. }) => {
                        Err(BackendError::Io(io::Error::other("short")))
                    }
                    other => other,
                },
                Violation::LargeReadBuffer => {
                    let mut all = vec![0u8; len as usize + 1];
                    let mut got = 0;
                    loop {
                        let n = body
                            .read(&mut all[got..])
                            .await
                            .map_err(BackendError::Stream)?;
                        if n == 0 {
                            break;
                        }
                        got += n;
                    }
                    let mut slice = &all[..got];
                    self.inner.put(name, len, &mut slice).await
                }
                Violation::PublishesPartialBody => {
                    // Publishes what arrived first, as an upload straight
                    // to the final name would, and replaces it once the body
                    // ends: only a dropped put leaves the partial object.
                    let mut buf = vec![0u8; STREAM_BUFFER];
                    let n = body.read(&mut buf).await.map_err(BackendError::Stream)?;
                    let mut first = buf[..n].to_vec();
                    if n == 0 || n as u64 == len {
                        let mut head = &first[..];
                        let mut chained = AsyncReadExt::chain(&mut head, body);
                        return self.inner.put(name, len, &mut chained).await;
                    }
                    let mut part = &first[..];
                    self.inner.put(name, n as u64, &mut part).await?;
                    loop {
                        let n = body.read(&mut buf).await.map_err(BackendError::Stream)?;
                        if n == 0 {
                            break;
                        }
                        first.extend_from_slice(&buf[..n]);
                    }
                    self.inner.delete(name).await?;
                    let mut all = &first[..];
                    self.inner.put(name, len, &mut all).await
                }
                _ => self.inner.put(name, len, body).await,
            }
        })
    }

    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            if let Violation::LargeWrites = self.violation {
                use tokio::io::AsyncWriteExt;
                let mut all = Vec::new();
                self.inner.get(name, range, &mut all).await?;
                return sink.write_all(&all).await.map_err(BackendError::Stream);
            }
            match (self.violation, self.inner.get(name, range, sink).await) {
                (Violation::AbsentAsUnavailable, Err(BackendError::NotFound)) => {
                    Err(BackendError::Unavailable)
                }
                (_, other) => other,
            }
        })
    }

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(async move {
            let first = self.unseen.lock().unwrap().remove(name.as_str());
            match (self.violation, self.inner.head(name).await) {
                (Violation::WrongHeadLength, Ok(mut found)) => {
                    found.len += 1;
                    Ok(found)
                }
                (Violation::AbsentAsUnavailable, Err(BackendError::NotFound)) => {
                    Err(BackendError::Unavailable)
                }
                (Violation::FalseReadAfterWrite, Ok(_)) if first => Err(BackendError::NotFound),
                (_, other) => other,
            }
        })
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        let limit = match self.violation {
            Violation::OversizedPages if limit < MAX_LIST_LIMIT => limit + 1,
            _ => limit,
        };
        Box::pin(async move {
            let mut page = self.inner.list(prefix, cursor, limit).await?;
            if let Violation::StaleListing = self.violation {
                let mut unlisted = self.unlisted.lock().unwrap();
                page.objects.retain(|o| !unlisted.remove(o.name.as_str()));
            }
            Ok(page)
        })
    }

    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            match self.violation {
                Violation::LazyDelete => self.inner.head(name).await.map(|_| ()),
                _ => self.inner.delete(name).await,
            }
        })
    }
}

#[tokio::test]
async fn the_suite_catches_each_violation() {
    for (violation, expected) in [
        (Violation::WrongHeadLength, "head rt-empty: length"),
        (Violation::Overwrites, "put over an existing object"),
        (Violation::ShortBodyAsIo, "put of a short body"),
        (Violation::LargeReadBuffer, "read buffer"),
        (Violation::LazyDelete, "head after delete"),
        (Violation::AbsentAsUnavailable, "get of an absent object"),
        (Violation::OversizedPages, "exceeds the limit 3"),
        (Violation::FalseReadAfterWrite, "right after its put"),
        (Violation::PublishesPartialBody, "head after a dropped put"),
        (Violation::LargeWrites, "get wrote"),
        (Violation::StaleListing, "(consistent_listing: true)"),
        (Violation::WrongPutReply, "reported length"),
        (Violation::UnstableProviderAccount, "provider account"),
        (Violation::EmptyProviderAccount, "provider account"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let broken = Arc::new(Broken {
            inner: local(&dir).await,
            violation,
            unseen: Default::default(),
            unlisted: Default::default(),
        });
        let message = suite_panic(broken).await;
        assert!(message.contains(expected), "{violation:?}: {message}");
    }
}

/// Claims settled absence (G4), but an ambiguous put is published late:
/// its object appears when the next put of the name arrives. With
/// `at_once`, the ambiguous put is published before it reports
/// `UnknownOutcome`, as a fault hook that stores by mistake would.
struct LatePublisher {
    inner: LocalDisk,
    at_once: bool,
    pending: std::sync::Mutex<Option<(ObjectName, Vec<u8>)>>,
}

impl Backend for LatePublisher {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        self.inner.check()
    }

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>> {
        self.inner.quota()
    }

    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(async move {
            use tokio::io::AsyncReadExt;
            let late = self.pending.lock().unwrap().take();
            let Some((late_name, bytes)) = late else {
                // The first put: accepted, but not yet published.
                let mut kept = Vec::new();
                body.read_to_end(&mut kept)
                    .await
                    .map_err(BackendError::Stream)?;
                if self.at_once {
                    let mut kept = &kept[..];
                    self.inner.put(name, len, &mut kept).await?;
                } else {
                    *self.pending.lock().unwrap() = Some((name.clone(), kept));
                }
                return Err(BackendError::UnknownOutcome);
            };
            let mut late_body = &bytes[..];
            self.inner
                .put(&late_name, bytes.len() as u64, &mut late_body)
                .await?;
            self.inner.put(name, len, body).await
        })
    }

    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        self.inner.get(name, range, sink)
    }

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        self.inner.head(name)
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        self.inner.list(prefix, cursor, limit)
    }

    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        self.inner.delete(name)
    }
}

async fn g4_panic(backend: Arc<dyn Backend>) -> String {
    let run = tokio::spawn(async move { contract::settled_put_absence(backend.as_ref()).await });
    let Err(error) = run.await else {
        panic!("the G4 check passed")
    };
    panic_message(error)
}

#[tokio::test]
async fn the_g4_check_catches_a_late_publication_and_needs_its_claim() {
    let dir = tempfile::tempdir().unwrap();
    let late = Arc::new(LatePublisher {
        inner: local(&dir).await,
        at_once: false,
        pending: Default::default(),
    });
    let message = g4_panic(late).await;
    assert!(message.contains("AlreadyExists"), "{message}");

    let dir = tempfile::tempdir().unwrap();
    let stored = Arc::new(LatePublisher {
        inner: local(&dir).await,
        at_once: true,
        pending: Default::default(),
    });
    let message = g4_panic(stored).await;
    assert!(
        message.contains("head after an ambiguous put that stored nothing"),
        "{message}"
    );

    // Only a backend that claims G4 is checked.
    let dir = tempfile::tempdir().unwrap();
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(0));
    let faulty = FaultyBackend::new(local(&dir).await, clock);
    faulty
        .faults()
        .set_capabilities(Some(Capabilities::new(Limit::Unknown)));
    faulty.faults().fail_puts_before_store(1);
    let message = g4_panic(Arc::new(faulty)).await;
    assert!(
        message.contains("only a backend that claims it"),
        "{message}"
    );
}

#[tokio::test]
async fn localdisk_enforces_bytes_slots_and_object_size() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = LocalDiskConfig::new(dir.path());
    config.quota_bytes = Some(1000);
    config.max_objects = Some(3);
    config.max_object_bytes = Some(600);
    let disk = LocalDisk::open(config).await.unwrap();

    let mut body = UntouchableReader;
    assert!(matches!(
        disk.put(&name("huge"), 601, &mut body).await,
        Err(BackendError::ObjectTooLarge {
            len: 601,
            limit: 600
        })
    ));
    put(&disk, "a", &[1; 600]).await.unwrap();
    assert!(matches!(
        put(&disk, "b", &[2; 401]).await,
        Err(BackendError::QuotaExceeded)
    ));
    assert!(matches!(
        disk.head(&name("b")).await,
        Err(BackendError::NotFound)
    ));
    put(&disk, "b", &[2; 400]).await.unwrap();
    let quota = disk.quota().await.unwrap();
    assert_eq!(
        (quota.bytes.used, quota.bytes.free()),
        (1000, Limit::Finite(0))
    );
    put(&disk, "c", &[]).await.unwrap();
    assert!(matches!(
        put(&disk, "d", &[]).await,
        Err(BackendError::ObjectSlotsExhausted)
    ));
    assert_eq!(disk.quota().await.unwrap().objects.used, 3);
    // A failed admission reserves nothing.
    assert_eq!(disk.quota().await.unwrap().bytes.used, 1000);
}

#[tokio::test]
async fn concurrent_puts_never_overcommit_the_quota() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = LocalDiskConfig::new(dir.path());
    config.quota_bytes = Some(4000);
    let disk = Arc::new(LocalDisk::open(config).await.unwrap());
    let tasks: Vec<_> = (0..10)
        .map(|i| {
            let disk = Arc::clone(&disk);
            tokio::spawn(
                async move { put(disk.as_ref(), &format!("p{i}"), &[i as u8; 1000]).await },
            )
        })
        .collect();
    let mut ok = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(()) => ok += 1,
            Err(BackendError::QuotaExceeded) => {}
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!(ok, 4);
    assert_eq!(disk.quota().await.unwrap().bytes.used, 4000);
    assert_eq!(list_all(disk.as_ref(), "p", 100).await.0.len(), 4);
}

#[tokio::test]
async fn localdisk_objects_and_usage_survive_reopening() {
    let dir = tempfile::tempdir().unwrap();
    {
        let disk = local(&dir).await;
        put(&disk, "kept", &data(5000, 4)).await.unwrap();
        put(&disk, "gone", &[1]).await.unwrap();
        disk.delete(&name("gone")).await.unwrap();
    }
    let disk = local(&dir).await;
    assert_eq!(get_all(&disk, "kept").await.unwrap(), data(5000, 4));
    assert!(matches!(
        disk.head(&name("gone")).await,
        Err(BackendError::NotFound)
    ));
    let quota = disk.quota().await.unwrap();
    assert_eq!((quota.bytes.used, quota.objects.used), (5000, 1));
}

#[tokio::test]
async fn a_cancelled_put_publishes_nothing_and_is_cleaned_up() {
    let dir = tempfile::tempdir().unwrap();
    let disk = local(&dir).await;
    let mut body = StallingReader {
        data: data(100_000, 5),
        pos: 0,
    };
    let stalled = name("stalled");
    let put_future = disk.put(&stalled, 200_000, &mut body);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), put_future)
            .await
            .is_err(),
        "the put must still be waiting for its body"
    );
    assert!(matches!(
        disk.head(&name("stalled")).await,
        Err(BackendError::NotFound)
    ));
    assert_eq!(
        disk.quota().await.unwrap().bytes.used,
        0,
        "reservation released"
    );
    let staging = dir.path().join("staging");
    assert_eq!(
        std::fs::read_dir(&staging).unwrap().count(),
        1,
        "abandoned staging file"
    );
    drop(disk);

    let disk = local(&dir).await;
    assert_eq!(
        std::fs::read_dir(&staging).unwrap().count(),
        0,
        "cleaned at open"
    );
    put(&disk, "stalled", &[1, 2, 3]).await.unwrap();
}

#[tokio::test]
async fn damaged_or_missing_storage_is_never_reported_as_good_data() {
    let dir = tempfile::tempdir().unwrap();
    let disk = local(&dir).await;
    put(&disk, "obj", &data(1000, 6)).await.unwrap();
    // Truncated behind the backend's back.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("objects/obj"))
        .unwrap();
    file.set_len(500).unwrap();
    assert_eq!(disk.head(&name("obj")).await.unwrap().len, 500);
    assert!(matches!(
        get(&disk, "obj", 0..1000).await,
        Err(BackendError::RangeNotSatisfiable { object_len: 500 })
    ));
    assert_eq!(
        get(&disk, "obj", 0..500).await.unwrap(),
        &data(1000, 6)[..500]
    );

    // A vanished account directory is an account failure, not a missing object.
    std::fs::remove_dir_all(dir.path().join("objects")).unwrap();
    assert!(matches!(disk.check().await, Err(BackendError::Io(_))));
    assert!(matches!(
        disk.list("", None, 10).await,
        Err(BackendError::Io(_))
    ));
    // G1: the object operations say the same. The pool's cleanup records a
    // `NotFound` from delete as removed, so it must never come from here.
    assert!(matches!(
        disk.head(&name("obj")).await,
        Err(BackendError::Io(_))
    ));
    assert!(matches!(
        get(&disk, "obj", 0..0).await,
        Err(BackendError::Io(_))
    ));
    assert!(matches!(
        disk.delete(&name("obj")).await,
        Err(BackendError::Io(_))
    ));
    assert!(matches!(
        put(&disk, "fresh", b"x").await,
        Err(BackendError::Io(_))
    ));
    // A file where the directory was: not a missing object either.
    std::fs::write(dir.path().join("objects"), b"x").unwrap();
    for result in [
        disk.head(&name("obj")).await.map(|_| ()),
        get(&disk, "obj", 0..0).await.map(|_| ()),
        disk.delete(&name("obj")).await,
    ] {
        assert!(
            result.is_err() && !matches!(result, Err(BackendError::NotFound)),
            "{result:?}"
        );
    }
    // Back in place (a disk mounted again): the object is reported again.
    std::fs::remove_file(dir.path().join("objects")).unwrap();
    std::fs::create_dir(dir.path().join("objects")).unwrap();
    assert!(matches!(
        disk.head(&name("obj")).await,
        Err(BackendError::NotFound)
    ));

    let missing = dir.path().join("no-such-root");
    assert!(matches!(
        LocalDisk::open(LocalDiskConfig::new(&missing)).await,
        Err(BackendError::Io(_))
    ));
    let file_root = dir.path().join("file-root");
    std::fs::write(&file_root, b"x").unwrap();
    assert!(matches!(
        LocalDisk::open(LocalDiskConfig::new(&file_root)).await,
        Err(BackendError::InvalidRequest(_))
    ));
}

struct Faulty {
    _dir: tempfile::TempDir,
    clock: Arc<FakeClock>,
    backend: Arc<FaultyBackend<LocalDisk>>,
}

async fn faulty() -> Faulty {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(1_000_000));
    let backend = FaultyBackend::new(local(&dir).await, Arc::clone(&clock) as Arc<dyn Clock>);
    Faulty {
        _dir: dir,
        clock,
        backend: Arc::new(backend),
    }
}

/// Every operation's outcome, in a fixed order.
async fn outcomes(b: &dyn Backend) -> Vec<String> {
    let label = |r: Result<(), BackendError>| match r {
        Ok(()) => "ok".to_owned(),
        Err(e) => format!("{e:?}"),
    };
    vec![
        label(b.check().await),
        label(b.quota().await.map(|_| ())),
        label(put(b, "probe-new", &[1]).await),
        label(get(b, "existing", 0..3).await.map(|_| ())),
        label(b.head(&name("existing")).await.map(|_| ())),
        label(b.list("", None, 10).await.map(|_| ())),
        label(b.delete(&name("probe-delete")).await),
    ]
}

#[tokio::test]
async fn each_condition_affects_the_operations_it_should() {
    let f = faulty().await;
    let b = f.backend.as_ref();
    let faults = f.backend.faults();
    put(b, "existing", &[1, 2, 3]).await.unwrap();
    for (condition, expect_put, expect_rest) in [
        (Condition::Unavailable, "Unavailable", "Unavailable"),
        (Condition::AuthExpired, "AuthExpired", "AuthExpired"),
        (Condition::Blocked, "Blocked", "Blocked"),
        (
            Condition::RateLimited {
                retry_after: Duration::from_secs(30),
            },
            "RateLimited { retry_after: Some(30s) }",
            "RateLimited { retry_after: Some(30s) }",
        ),
        (Condition::QuotaFull, "QuotaExceeded", "ok"),
    ] {
        put(b, "probe-delete", &[0]).await.unwrap();
        faults.set(condition, None);
        let got = outcomes(b).await;
        let rest = if expect_rest == "ok" {
            // A full account still reads, lists, and deletes.
            vec!["ok", "ok", expect_put, "ok", "ok", "ok", "ok"]
        } else {
            vec![expect_rest; 7]
        };
        assert_eq!(got, rest, "{condition:?}");
        faults.clear(condition);
        if b.head(&name("probe-delete")).await.is_ok() {
            b.delete(&name("probe-delete")).await.unwrap();
        }
        if b.head(&name("probe-new")).await.is_ok() {
            b.delete(&name("probe-new")).await.unwrap();
        }
        assert_eq!(
            get_all(b, "existing").await.unwrap(),
            [1, 2, 3],
            "data intact"
        );
    }
}

#[tokio::test]
async fn coexisting_conditions_report_the_most_severe_and_keep_the_rest() {
    let f = faulty().await;
    let b = f.backend.as_ref();
    let faults = f.backend.faults();
    put(b, "existing", &[1, 2, 3]).await.unwrap();
    faults.set(Condition::QuotaFull, None);
    faults.set(Condition::Unavailable, None);
    faults.set(Condition::AuthExpired, None);
    faults.set(Condition::Blocked, None);
    assert!(matches!(b.check().await, Err(BackendError::Blocked)));
    faults.clear(Condition::Blocked);
    assert!(matches!(b.check().await, Err(BackendError::AuthExpired)));
    faults.clear(Condition::AuthExpired);
    assert!(matches!(b.check().await, Err(BackendError::Unavailable)));
    faults.clear(Condition::Unavailable);
    // Logging back in does not pretend the full account has space.
    assert_eq!(get_all(b, "existing").await.unwrap(), [1, 2, 3]);
    assert!(matches!(
        put(b, "x", &[1]).await,
        Err(BackendError::QuotaExceeded)
    ));
    assert_eq!(b.quota().await.unwrap().bytes.free(), Limit::Finite(0));
    faults.clear(Condition::QuotaFull);
    put(b, "x", &[1]).await.unwrap();
}

#[tokio::test]
async fn timed_conditions_expire_on_the_fake_clock() {
    let f = faulty().await;
    let b = f.backend.as_ref();
    let faults = f.backend.faults();
    let now = f.clock.now_ms();
    faults.set(Condition::Unavailable, Some(now + 5_000));
    assert!(matches!(b.check().await, Err(BackendError::Unavailable)));
    f.clock.advance(Duration::from_millis(4_999));
    assert!(matches!(b.check().await, Err(BackendError::Unavailable)));
    f.clock.advance(Duration::from_millis(1));
    b.check().await.unwrap();

    let now = f.clock.now_ms();
    faults.set(
        Condition::RateLimited {
            retry_after: Duration::from_secs(60),
        },
        Some(now + 10_000),
    );
    let retry = |r: Result<(), BackendError>| match r {
        Err(BackendError::RateLimited { retry_after }) => retry_after,
        other => panic!("{other:?}"),
    };
    assert_eq!(retry(b.check().await), Some(Duration::from_secs(10)));
    f.clock.advance(Duration::from_secs(4));
    assert_eq!(retry(b.check().await), Some(Duration::from_secs(6)));
    f.clock.advance(Duration::from_secs(6));
    b.check().await.unwrap();
}

#[tokio::test]
async fn latency_waits_for_the_fake_clock() {
    let f = faulty().await;
    put(f.backend.as_ref(), "obj", &[4, 5]).await.unwrap();
    f.backend.faults().set_latency(Duration::from_secs(2));
    let settle = async || {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    };
    // One delayed operation per task, so each deadline starts before the
    // clock moves.
    let backend = Arc::clone(&f.backend);
    let task = tokio::spawn(async move { get(backend.as_ref(), "obj", 0..2).await });
    settle().await;
    assert!(!task.is_finished(), "no progress without the clock");
    f.clock.advance(Duration::from_millis(1_999));
    settle().await;
    assert!(!task.is_finished());
    f.clock.advance(Duration::from_millis(1));
    assert_eq!(task.await.unwrap().unwrap(), [4, 5]);

    let backend = Arc::clone(&f.backend);
    let task = tokio::spawn(async move { backend.check().await });
    settle().await;
    assert!(!task.is_finished());
    f.clock.advance(Duration::from_secs(2));
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn corrupt_reads_deliver_damaged_bytes_for_the_format_to_reject() {
    let f = faulty().await;
    let b = f.backend.as_ref();
    let bytes = data(STREAM_BUFFER + 10, 7);
    put(b, "obj", &bytes).await.unwrap();
    f.backend.faults().set_corrupt_reads(true);
    let got = get_all(b, "obj").await.unwrap();
    assert_eq!(got.len(), bytes.len());
    assert_eq!(got[0], !bytes[0]);
    assert_eq!(got[1..], bytes[1..]);
    f.backend.faults().set_corrupt_reads(false);
    assert_eq!(get_all(b, "obj").await.unwrap(), bytes);
}

#[tokio::test]
async fn an_ambiguous_put_is_reconciled_not_blindly_repeated() {
    let f = faulty().await;
    let b = f.backend.as_ref();
    let faults = f.backend.faults();

    // Stored, but the reply was lost.
    faults.lose_put_replies(1);
    assert!(matches!(
        put(b, "lost-reply", &[1, 2, 3]).await,
        Err(BackendError::UnknownOutcome)
    ));
    let found = b.head(&name("lost-reply")).await.unwrap();
    assert_eq!(found.len, 3);
    assert_eq!(get_all(b, "lost-reply").await.unwrap(), [1, 2, 3]);
    assert!(matches!(
        put(b, "lost-reply", &[1, 2, 3]).await,
        Err(BackendError::AlreadyExists)
    ));

    // Failed before storing: reconciliation finds nothing, a retry succeeds.
    faults.fail_puts_before_store(1);
    assert!(matches!(
        put(b, "never-stored", &[9]).await,
        Err(BackendError::UnknownOutcome)
    ));
    assert!(matches!(
        b.head(&name("never-stored")).await,
        Err(BackendError::NotFound)
    ));
    put(b, "never-stored", &[9]).await.unwrap();
    assert!(!BackendError::UnknownOutcome.is_retryable());
}

#[tokio::test]
async fn stale_listings_and_hidden_objects_are_not_deletion_evidence() {
    let f = faulty().await;
    let b = f.backend.as_ref();
    let faults = f.backend.faults();
    put(b, "old", &[1]).await.unwrap();
    faults.begin_stale_listing();
    put(b, "fresh", &[2]).await.unwrap();
    assert_eq!(list_all(b, "", 10).await.0, ["old"]);
    assert_eq!(get_all(b, "fresh").await.unwrap(), [2]);
    faults.end_stale_listing();
    assert_eq!(list_all(b, "", 10).await.0, ["fresh", "old"]);

    faults.hide(&name("old"));
    assert!(matches!(
        b.head(&name("old")).await,
        Err(BackendError::NotFound)
    ));
    assert!(matches!(
        get(b, "old", 0..1).await,
        Err(BackendError::NotFound)
    ));
    assert!(matches!(
        b.delete(&name("old")).await,
        Err(BackendError::NotFound)
    ));
    assert_eq!(list_all(b, "", 10).await.0, ["fresh"]);
    // The object was never gone.
    assert!(f.backend.inner().head(&name("old")).await.is_ok());
    faults.unhide(&name("old"));
    assert_eq!(get_all(b, "old").await.unwrap(), [1]);
}

fn panic_message(error: tokio::task::JoinError) -> String {
    let payload = error.into_panic();
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

async fn suite_panic(backend: Arc<dyn Backend>) -> String {
    let run = tokio::spawn(async move { contract::run(backend.as_ref()).await });
    let Err(error) = run.await else {
        panic!("the suite passed")
    };
    panic_message(error)
}

#[tokio::test]
async fn the_suite_runs_only_on_an_empty_account_that_fits_its_objects() {
    let dir = tempfile::tempdir().unwrap();
    let disk = local(&dir).await;
    put(&disk, "someone-elses", &[1]).await.unwrap();
    let message = suite_panic(Arc::new(disk)).await;
    assert!(message.contains("needs an empty account"), "{message}");
    // The object it found was left alone.
    assert_eq!(
        get_all(&local(&dir).await, "someone-elses").await.unwrap(),
        [1]
    );

    let dir = tempfile::tempdir().unwrap();
    let mut config = LocalDiskConfig::new(dir.path());
    config.max_object_bytes = Some(contract::LARGEST_OBJECT - 1);
    let message = suite_panic(Arc::new(LocalDisk::open(config).await.unwrap())).await;
    assert!(message.contains("needs an account accepting"), "{message}");
    assert!(list_all(&local(&dir).await, "", 10).await.0.is_empty());
}
