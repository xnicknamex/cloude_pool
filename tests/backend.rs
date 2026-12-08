//! The storage-account contract, run against every backend, plus localdisk
//! limits, durability, and cancellation, and the deterministic fault wrapper.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use cloude_pool::clock::{Clock, FakeClock};
use cloude_pool::hosts::{
    Backend, BackendError, Condition, FaultyBackend, Limit, LocalDisk, LocalDiskConfig, ObjectName,
    STREAM_BUFFER,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

fn name(s: &str) -> ObjectName {
    ObjectName::new(s).unwrap()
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

impl TrackingReader {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            pos: 0,
            max_request: 0,
        }
    }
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

/// The behavior every backend must provide, on an empty account.
async fn contract(b: &dyn Backend) {
    // Exact round trips, including an empty and a multi-buffer object.
    for (n, len) in [
        ("empty", 0usize),
        ("one", 1),
        ("big", 3 * STREAM_BUFFER + 17),
    ] {
        let bytes = data(len, 1);
        put(b, n, &bytes).await.unwrap();
        assert_eq!(b.head(&name(n)).await.unwrap().len, len as u64);
        assert_eq!(get_all(b, n).await.unwrap(), bytes, "{n}");
    }

    // Ranges are exact or refused.
    let bytes = data(3 * STREAM_BUFFER + 17, 1);
    let len = bytes.len() as u64;
    for range in [0..len, len..len, 0..0, 5..6, 100..70_000, len - 1..len] {
        assert_eq!(
            get(b, "big", range.clone()).await.unwrap(),
            &bytes[range.start as usize..range.end as usize],
            "{range:?}"
        );
    }
    for range in [0..len + 1, len + 1..len + 1, len..len + 5] {
        assert!(
            matches!(
                get(b, "big", range.clone()).await,
                Err(BackendError::RangeNotSatisfiable { object_len }) if object_len == len
            ),
            "{range:?}"
        );
    }
    #[allow(clippy::reversed_empty_ranges)]
    let backwards = 6..5;
    assert!(matches!(
        get(b, "big", backwards).await,
        Err(BackendError::InvalidRequest(_))
    ));
    assert!(matches!(
        get(b, "absent", 0..0).await,
        Err(BackendError::NotFound)
    ));
    assert!(matches!(
        b.head(&name("absent")).await,
        Err(BackendError::NotFound)
    ));

    // Objects are immutable.
    assert!(matches!(
        put(b, "one", &[9, 9]).await,
        Err(BackendError::AlreadyExists)
    ));
    assert_eq!(get_all(b, "one").await.unwrap(), data(1, 1));

    // Wrong body lengths publish nothing.
    let mut short: &[u8] = &[1, 2, 3];
    assert!(matches!(
        b.put(&name("short"), 4, &mut short).await,
        Err(BackendError::BodyTooShort {
            expected: 4,
            got: 3
        })
    ));
    let mut long: &[u8] = &[1, 2, 3, 4, 5];
    assert!(matches!(
        b.put(&name("long"), 4, &mut long).await,
        Err(BackendError::BodyTooLong { expected: 4 })
    ));
    for n in ["short", "long"] {
        assert!(matches!(
            b.head(&name(n)).await,
            Err(BackendError::NotFound)
        ));
        put(b, n, &[7; 4]).await.unwrap();
    }

    // Bounded buffers both ways.
    let mut body = TrackingReader::new(data(1 << 20, 3));
    b.put(&name("streamed"), 1 << 20, &mut body).await.unwrap();
    assert!(body.max_request <= STREAM_BUFFER, "{}", body.max_request);
    let mut sink = TrackingWriter::default();
    b.get(&name("streamed"), 0..1 << 20, &mut sink)
        .await
        .unwrap();
    assert!(sink.max_write <= STREAM_BUFFER, "{}", sink.max_write);
    assert_eq!(sink.out, data(1 << 20, 3));

    // Paged listings.
    for i in 0..7 {
        put(b, &format!("list-a-{i}"), &[i]).await.unwrap();
    }
    put(b, "list-b-0", &[0]).await.unwrap();
    let (names, pages) = list_all(b, "list-a-", 3).await;
    assert_eq!(
        names,
        (0..7).map(|i| format!("list-a-{i}")).collect::<Vec<_>>()
    );
    assert_eq!(pages, 3);
    assert_eq!(list_all(b, "list-", 1000).await.0.len(), 8);
    assert_eq!(list_all(b, "list-b", 1).await.0, ["list-b-0"]);
    assert!(list_all(b, "nothing", 5).await.0.is_empty());
    for bad in [0, 1001] {
        assert!(matches!(
            b.list("", None, bad).await,
            Err(BackendError::InvalidRequest(_))
        ));
    }

    // Usage follows puts and deletes.
    let before = b.quota().await.unwrap();
    put(b, "counted", &[0; 1000]).await.unwrap();
    let after = b.quota().await.unwrap();
    assert_eq!(after.bytes.used, before.bytes.used + 1000);
    assert_eq!(after.objects.used, before.objects.used + 1);
    b.delete(&name("counted")).await.unwrap();
    assert_eq!(b.quota().await.unwrap(), before);
    assert!(matches!(
        b.head(&name("counted")).await,
        Err(BackendError::NotFound)
    ));
    assert!(matches!(
        b.delete(&name("counted")).await,
        Err(BackendError::NotFound)
    ));
    b.check().await.unwrap();
}

async fn local(dir: &tempfile::TempDir) -> LocalDisk {
    LocalDisk::open(LocalDiskConfig::new(dir.path()))
        .await
        .unwrap()
}

#[tokio::test]
async fn localdisk_meets_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    contract(&local(&dir).await).await;
}

#[tokio::test]
async fn the_fault_wrapper_without_faults_meets_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(0));
    contract(&FaultyBackend::new(local(&dir).await, clock)).await;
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
