//! M3-2: persistent WebDAV locks, the actor checks every namespace change
//! runs, atomic replacement of directories, ETags and preconditions, and
//! fenced namespace mutations. Time is a fake wall clock shared by the auth
//! service and the namespace; no network is involved.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use cloude_pool::auth::{Auth, AuthPolicy, Capability, Grant, Password, Principal};
use cloude_pool::clock::{FakeClock, WallClock};
use cloude_pool::metadata::{FenceRejected, WriteFence};
use cloude_pool::namespace::{
    Actor, CommitPrecondition, ETag, FileVersionId, LockDepth, LockHolder, LockRequest, LockToken,
    MAX_LIVE_LOCKS, MoveMode, Namespace, NamespaceError, NodeKind,
};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::pool::{
    BackendSet, CopyDepth, MAX_COPY_NODES, Pool, PoolError, PoolKeys, PoolOptions,
};
use common::{TestPool, bulk_tree, names, p, put_file, raw_pool};

const START_MS: u64 = 1_800_000_000_000;
const USER: &str = "owner";
const PASSWORD: &str = "correct horse battery staple";

struct World {
    t: TestPool,
    clock: Arc<FakeClock>,
    auth: Auth,
    ns: Namespace,
    /// Two read-write devices, a read-only device, and an owner session.
    a: Grant,
    b: Grant,
    ro: Grant,
    owner: Grant,
    a_id: cloude_pool::auth::DeviceId,
}

impl World {
    async fn new() -> Self {
        let t = TestPool::new().await;
        let clock = Arc::new(FakeClock::new(START_MS));
        let wall = Arc::clone(&clock) as Arc<dyn WallClock>;
        let auth = Auth::new(&t.store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
        auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
            .await
            .unwrap();
        let device = async |label: &str, capability| {
            let new = auth.create_device(label, capability, None).await.unwrap();
            let grant = auth.device(USER, &new.password.to_text()).await.unwrap();
            (new, grant)
        };
        let (a_new, a) = device("a", Capability::ReadWrite).await;
        let (_, b) = device("b", Capability::ReadWrite).await;
        let (_, ro) = device("ro", Capability::ReadOnly).await;
        let session = auth
            .login(USER, &Password::attempt(PASSWORD))
            .await
            .unwrap();
        let owner = auth.session(&session.token).await.unwrap();
        let ns = Namespace::with_clock(&t.store, wall);
        Self {
            t,
            clock,
            auth,
            ns,
            a,
            b,
            ro,
            owner,
            a_id: a_new.device.id,
        }
    }

    async fn lock(&self, grant: &Grant, path: &str, depth: LockDepth) -> LockToken {
        self.ns
            .lock(&p(path), request(depth, None), &grant.actor(Vec::new()))
            .await
            .unwrap()
            .lock
            .token
    }

    async fn tree(&self) {
        self.ns.create_dir(&p("/docs")).await.unwrap();
        self.ns.create_dir(&p("/other")).await.unwrap();
        put_file(&self.ns, "/docs/a.txt", 3).await;
        put_file(&self.ns, "/other/x.txt", 4).await;
    }
}

fn request(depth: LockDepth, timeout: Option<Duration>) -> LockRequest {
    LockRequest {
        depth,
        owner: Some("<D:href>mailto:someone</D:href>".into()),
        timeout,
    }
}

fn locked_at<T: std::fmt::Debug>(result: Result<T, NamespaceError>, root: &str) {
    match result {
        Err(NamespaceError::Locked { path }) => assert_eq!(path, p(root)),
        other => panic!("expected Locked at {root}, got {other:?}"),
    }
}

// ---------------------------------------------------------------- holder and token

#[tokio::test]
async fn a_lock_admits_only_its_holder_with_its_token() {
    let w = World::new().await;
    w.tree().await;
    let token = w.lock(&w.a, "/docs/a.txt", LockDepth::Zero).await;

    // Another device, even with the token; the holder without it; the system.
    locked_at(
        w.ns.delete_as(&p("/docs/a.txt"), &w.b.actor(vec![token.clone()]))
            .await,
        "/docs/a.txt",
    );
    locked_at(
        w.ns.delete_as(&p("/docs/a.txt"), &w.a.actor(Vec::new()))
            .await,
        "/docs/a.txt",
    );
    locked_at(w.ns.delete(&p("/docs/a.txt")).await, "/docs/a.txt");
    let staged = w.ns.stage_version(9).await.unwrap();
    locked_at(
        w.ns.commit_version(staged.id, &p("/docs/a.txt"), CommitPrecondition::Any)
            .await,
        "/docs/a.txt",
    );
    locked_at(
        w.ns.move_node(&p("/docs/a.txt"), &p("/a.txt"), MoveMode::NoReplace)
            .await,
        "/docs/a.txt",
    );
    locked_at(
        w.ns.move_node(&p("/other/x.txt"), &p("/docs/a.txt"), MoveMode::Replace)
            .await,
        "/docs/a.txt",
    );
    // A depth-0 lock on a file does not cover its siblings or parent.
    put_file(&w.ns, "/docs/b.txt", 1).await;
    w.ns.delete_as(&p("/docs/b.txt"), &w.b.actor(Vec::new()))
        .await
        .unwrap();
    // Reads are never blocked.
    assert_eq!(
        w.ns.stat(&p("/docs/a.txt")).await.unwrap().size_bytes,
        Some(3)
    );

    // The holder with its token may move it; the lock stays behind.
    w.ns.move_node_as(
        &p("/docs/a.txt"),
        &p("/a.txt"),
        MoveMode::NoReplace,
        &w.a.actor(vec![token.clone()]),
    )
    .await
    .unwrap();
    assert!(w.ns.live_locks().await.unwrap().is_empty());
    w.ns.delete_as(&p("/a.txt"), &w.b.actor(Vec::new()))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_depth_infinity_lock_covers_the_subtree_and_its_membership() {
    let w = World::new().await;
    w.tree().await;
    w.ns.create_dir(&p("/docs/sub")).await.unwrap();
    let token = w.lock(&w.a, "/docs", LockDepth::Infinity).await;
    let b = w.b.actor(Vec::new());

    locked_at(w.ns.create_dir_as(&p("/docs/new"), &b).await, "/docs");
    locked_at(w.ns.create_dir_as(&p("/docs/sub/new"), &b).await, "/docs");
    locked_at(w.ns.delete_as(&p("/docs/a.txt"), &b).await, "/docs");
    locked_at(
        w.ns.move_node_as(
            &p("/other/x.txt"),
            &p("/docs/x.txt"),
            MoveMode::NoReplace,
            &b,
        )
        .await,
        "/docs",
    );
    locked_at(
        w.ns.move_node_as(&p("/docs/sub"), &p("/sub"), MoveMode::NoReplace, &b)
            .await,
        "/docs",
    );
    locked_at(
        w.ns.check_writable(&p("/docs/sub/new.txt"), &b).await,
        "/docs",
    );
    w.ns.check_writable(&p("/other/new.txt"), &b).await.unwrap();

    // The holder works inside its lock, and nodes moved in fall under it.
    let a = w.a.actor(vec![token.clone()]);
    w.ns.create_dir_as(&p("/docs/new"), &a).await.unwrap();
    w.ns.move_node_as(
        &p("/other/x.txt"),
        &p("/docs/x.txt"),
        MoveMode::NoReplace,
        &a,
    )
    .await
    .unwrap();
    locked_at(w.ns.delete_as(&p("/docs/x.txt"), &b).await, "/docs");
    let covering = w.ns.locks_covering(&p("/docs/sub")).await.unwrap();
    assert_eq!(covering.len(), 1);
    assert_eq!(covering[0].root, p("/docs"));
    assert_eq!(covering[0].token, token);
    assert_eq!(covering[0].holder, w.a.lock_holder());
    assert_eq!(
        covering[0].owner.as_deref(),
        Some("<D:href>mailto:someone</D:href>")
    );
}

#[tokio::test]
async fn a_depth_zero_collection_lock_protects_membership_not_member_content() {
    let w = World::new().await;
    w.tree().await;
    w.lock(&w.a, "/docs", LockDepth::Zero).await;
    let b = w.b.actor(Vec::new());
    locked_at(w.ns.create_dir_as(&p("/docs/new"), &b).await, "/docs");
    locked_at(w.ns.delete_as(&p("/docs/a.txt"), &b).await, "/docs");
    locked_at(
        w.ns.move_node_as(
            &p("/docs/a.txt"),
            &p("/docs/b.txt"),
            MoveMode::NoReplace,
            &b,
        )
        .await,
        "/docs",
    );
    // Moving a member out changes the locked collection too.
    locked_at(
        w.ns.move_node_as(
            &p("/docs/a.txt"),
            &p("/other/a.txt"),
            MoveMode::NoReplace,
            &b,
        )
        .await,
        "/docs",
    );
    // Replacing an existing member's content leaves the membership alone.
    let staged = w.ns.stage_version(5).await.unwrap();
    w.ns.commit_version(staged.id, &p("/docs/a.txt"), CommitPrecondition::Any)
        .await
        .unwrap();
    w.ns.check_writable(&p("/docs/a.txt"), &b).await.unwrap();
}

#[tokio::test]
async fn a_lock_inside_a_subtree_blocks_deleting_or_replacing_the_subtree() {
    let w = World::new().await;
    w.tree().await;
    let token = w.lock(&w.a, "/docs/a.txt", LockDepth::Zero).await;
    let b = w.b.actor(Vec::new());
    locked_at(w.ns.delete_as(&p("/docs"), &b).await, "/docs/a.txt");
    locked_at(
        w.ns.move_node_as(&p("/other"), &p("/docs"), MoveMode::Replace, &b)
            .await,
        "/docs/a.txt",
    );
    locked_at(
        w.ns.move_node_as(&p("/docs"), &p("/moved"), MoveMode::NoReplace, &b)
            .await,
        "/docs/a.txt",
    );
    assert_eq!(names(&w.ns, "/").await, ["docs", "other"]);
    assert_eq!(names(&w.ns, "/docs").await, ["a.txt"]);

    // With the token, the holder deletes the subtree and the lock with it.
    let summary =
        w.ns.delete_as(&p("/docs"), &w.a.actor(vec![token]))
            .await
            .unwrap();
    assert_eq!((summary.directories, summary.files), (1, 1));
    assert!(w.ns.live_locks().await.unwrap().is_empty());
    assert_eq!(lock_rows(&w).await, 0, "rows of deleted roots are removed");
}

/// Rows in the lock table, live or not.
async fn lock_rows(w: &World) -> i64 {
    let raw = raw_pool(&w.t.dir.path().join("metadata.sqlite3")).await;
    let n = sqlx::query_scalar("SELECT COUNT(*) FROM dav_locks")
        .fetch_one(&raw)
        .await
        .unwrap();
    raw.close().await;
    n
}

#[tokio::test]
async fn exclusive_locks_conflict_whoever_holds_them() {
    let w = World::new().await;
    w.tree().await;
    w.lock(&w.a, "/docs/a.txt", LockDepth::Zero).await;
    for (grant, path, depth, root) in [
        (&w.a, "/docs/a.txt", LockDepth::Zero, "/docs/a.txt"),
        (&w.b, "/docs/a.txt", LockDepth::Zero, "/docs/a.txt"),
        (&w.b, "/docs", LockDepth::Infinity, "/docs/a.txt"),
        (&w.b, "/", LockDepth::Infinity, "/docs/a.txt"),
    ] {
        locked_at(
            w.ns.lock(&p(path), request(depth, None), &grant.actor(Vec::new()))
                .await,
            root,
        );
    }
    // A depth-0 lock on the parent does not overlap a lock on a member.
    w.lock(&w.b, "/docs", LockDepth::Zero).await;
    let other = w.lock(&w.b, "/other", LockDepth::Infinity).await;
    locked_at(
        w.ns.lock(
            &p("/other/x.txt"),
            request(LockDepth::Zero, None),
            &w.b.actor(vec![other]),
        )
        .await,
        "/other",
    );
    assert_eq!(w.ns.live_locks().await.unwrap().len(), 3);
}

// ---------------------------------------------------------------- lock lifecycle

#[tokio::test]
async fn locking_an_unmapped_path_creates_an_empty_file() {
    let w = World::new().await;
    w.tree().await;
    let a = w.a.actor(Vec::new());
    let outcome =
        w.ns.lock(&p("/docs/new.docx"), request(LockDepth::Zero, None), &a)
            .await
            .unwrap();
    assert!(outcome.created);
    let node = w.ns.stat(&p("/docs/new.docx")).await.unwrap();
    assert_eq!((node.kind, node.size_bytes), (NodeKind::File, Some(0)));
    let again =
        w.ns.lock(&p("/docs/a.txt"), request(LockDepth::Zero, None), &a)
            .await
            .unwrap();
    assert!(!again.created);
    assert!(matches!(
        w.ns.lock(&p("/missing/new.docx"), request(LockDepth::Zero, None), &a)
            .await,
        Err(NamespaceError::NotFound(path)) if path == p("/missing")
    ));
    // A parent locked by someone else refuses the creation and the lock.
    w.lock(&w.b, "/other", LockDepth::Zero).await;
    locked_at(
        w.ns.lock(&p("/other/new.docx"), request(LockDepth::Zero, None), &a)
            .await,
        "/other",
    );
    assert!(matches!(
        w.ns.stat(&p("/other/new.docx")).await,
        Err(NamespaceError::NotFound(_))
    ));
}

#[tokio::test]
async fn locks_expire_and_refresh_restarts_the_timeout() {
    let w = World::new().await;
    w.tree().await;
    let infinite =
        w.ns.lock(
            &p("/other"),
            request(LockDepth::Zero, None),
            &w.a.actor(Vec::new()),
        )
        .await
        .unwrap()
        .lock;
    assert_eq!(infinite.timeout, Duration::from_secs(3600));
    assert_eq!(
        infinite.expires_at_ms,
        i64::try_from(START_MS).unwrap() + 3_600_000
    );

    let minute = Some(Duration::from_secs(60));
    let token =
        w.ns.lock(
            &p("/docs/a.txt"),
            request(LockDepth::Zero, minute),
            &w.a.actor(Vec::new()),
        )
        .await
        .unwrap()
        .lock
        .token;
    let b = w.b.actor(Vec::new());
    w.clock.advance(Duration::from_secs(50));
    let refreshed =
        w.ns.refresh_lock(&p("/docs/a.txt"), &token, minute, &w.a.actor(Vec::new()))
            .await
            .unwrap();
    assert_eq!(refreshed.timeout, Duration::from_secs(60));
    w.clock.advance(Duration::from_secs(50));
    locked_at(w.ns.delete_as(&p("/docs/a.txt"), &b).await, "/docs/a.txt");

    // Refreshing needs the holder and a path the lock covers.
    assert!(matches!(
        w.ns.refresh_lock(&p("/docs/a.txt"), &token, minute, &b)
            .await,
        Err(NamespaceError::LockNotHeld)
    ));
    assert!(matches!(
        w.ns.refresh_lock(&p("/docs"), &token, minute, &w.a.actor(Vec::new()))
            .await,
        Err(NamespaceError::LockNotFound)
    ));

    w.clock.advance(Duration::from_secs(11));
    w.ns.delete_as(&p("/docs/a.txt"), &b).await.unwrap();
    assert!(matches!(
        w.ns.refresh_lock(&p("/docs"), &token, minute, &w.a.actor(Vec::new()))
            .await,
        Err(NamespaceError::LockNotFound)
    ));
    assert_eq!(w.ns.live_locks().await.unwrap().len(), 1);
}

#[tokio::test]
async fn unlock_needs_the_holder_and_a_covered_path() {
    let w = World::new().await;
    w.tree().await;
    let token = w.lock(&w.a, "/docs", LockDepth::Infinity).await;
    assert!(matches!(
        w.ns.unlock(&p("/docs"), &token, &w.b.actor(Vec::new()))
            .await,
        Err(NamespaceError::LockNotHeld)
    ));
    assert!(matches!(
        w.ns.unlock(&p("/other"), &token, &w.a.actor(Vec::new()))
            .await,
        Err(NamespaceError::LockNotFound)
    ));
    // Any path inside the lock's scope identifies it.
    w.ns.unlock(&p("/docs/a.txt"), &token, &w.a.actor(Vec::new()))
        .await
        .unwrap();
    assert!(matches!(
        w.ns.unlock(&p("/docs"), &token, &w.a.actor(Vec::new()))
            .await,
        Err(NamespaceError::LockNotFound)
    ));
    w.ns.delete_as(&p("/docs/a.txt"), &w.b.actor(Vec::new()))
        .await
        .unwrap();
}

#[tokio::test]
async fn only_an_owner_session_breaks_a_lock() {
    let w = World::new().await;
    w.tree().await;
    let token = w.lock(&w.a, "/docs", LockDepth::Infinity).await;
    for actor in [
        w.b.actor(Vec::new()),
        w.a.actor(vec![token.clone()]),
        Actor::system(),
    ] {
        assert!(matches!(
            w.ns.break_lock(&token, &actor).await,
            Err(NamespaceError::NotPermitted(_))
        ));
    }
    let broken =
        w.ns.break_lock(&token, &w.owner.actor(Vec::new()))
            .await
            .unwrap();
    assert_eq!(broken.root, p("/docs"));
    assert!(matches!(
        w.ns.break_lock(&token, &w.owner.actor(Vec::new())).await,
        Err(NamespaceError::LockNotFound)
    ));
    w.ns.delete_as(&p("/docs"), &w.b.actor(Vec::new()))
        .await
        .unwrap();
}

#[tokio::test]
async fn revoking_the_holder_releases_its_locks() {
    let w = World::new().await;
    w.tree().await;
    let token = w.lock(&w.a, "/docs", LockDepth::Infinity).await;
    let session_lock = w.lock(&w.owner, "/other", LockDepth::Zero).await;
    assert!(matches!(w.owner.lock_holder(), LockHolder::Session(_)));
    w.auth.revoke_device(w.a_id).await.unwrap();
    let locks = w.ns.live_locks().await.unwrap();
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].token, session_lock);
    w.ns.delete_as(&p("/docs/a.txt"), &w.b.actor(Vec::new()))
        .await
        .unwrap();
    // The revoked device's own token no longer helps it either.
    assert!(matches!(
        w.ns.create_dir_as(&p("/docs/x"), &w.a.actor(vec![token]))
            .await,
        Err(NamespaceError::Fenced(FenceRejected::CredentialInvalid))
    ));
    // Ending the owner session releases its lock too.
    let Principal::Owner(session) = w.owner.principal() else {
        panic!("owner grant")
    };
    w.auth.revoke_session(session).await.unwrap();
    assert!(w.ns.live_locks().await.unwrap().is_empty());
    w.ns.delete_as(&p("/other"), &w.b.actor(Vec::new()))
        .await
        .unwrap();
}

#[tokio::test]
async fn who_cannot_lock() {
    let w = World::new().await;
    w.tree().await;
    assert!(matches!(
        w.ns.lock(
            &p("/docs"),
            request(LockDepth::Zero, None),
            &w.ro.actor(Vec::new())
        )
        .await,
        Err(NamespaceError::Fenced(FenceRejected::ReadOnly))
    ));
    assert!(matches!(
        w.ns.lock(
            &p("/docs"),
            request(LockDepth::Zero, None),
            &Actor::system()
        )
        .await,
        Err(NamespaceError::NoLockHolder)
    ));
    assert!(matches!(
        w.ns.lock(
            &p("/docs"),
            request(LockDepth::Zero, None),
            &Actor::fenced(&w.a)
        )
        .await,
        Err(NamespaceError::NoLockHolder)
    ));
    let long = LockRequest {
        depth: LockDepth::Zero,
        owner: Some("x".repeat(4097)),
        timeout: None,
    };
    assert!(matches!(
        w.ns.lock(&p("/docs"), long, &w.a.actor(Vec::new())).await,
        Err(NamespaceError::LockOwnerTooLong(4097))
    ));
    assert!(w.ns.live_locks().await.unwrap().is_empty());
}

#[tokio::test]
async fn locks_survive_a_restart() {
    let w = World::new().await;
    w.tree().await;
    let token = w.lock(&w.a, "/docs", LockDepth::Infinity).await;
    let World { t, clock, a, b, .. } = w;
    let t = t.restart().await;
    let wall = Arc::clone(&clock) as Arc<dyn WallClock>;
    let ns = Namespace::with_clock(&t.store, wall);
    // Grants are re-checked against the database, so the old ones stand in
    // for credentials presented again after the restart.
    locked_at(
        ns.delete_as(&p("/docs"), &b.actor(Vec::new())).await,
        "/docs",
    );
    let locks = ns.live_locks().await.unwrap();
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].token, token);
    ns.delete_as(&p("/docs"), &a.actor(vec![token]))
        .await
        .unwrap();
}

// ---------------------------------------------------------------- replacement

#[tokio::test]
async fn replace_moves_atomically_onto_directories_and_files() {
    let w = World::new().await;
    w.tree().await;
    w.ns.create_dir(&p("/docs/deep")).await.unwrap();
    let replaced = put_file(&w.ns, "/docs/deep/z.txt", 7).await;

    // Directory onto directory: the destination subtree is tombstoned.
    let moved =
        w.ns.move_node(&p("/other"), &p("/docs"), MoveMode::Replace)
            .await
            .unwrap();
    assert_eq!(names(&w.ns, "/").await, ["docs"]);
    assert_eq!(names(&w.ns, "/docs").await, ["x.txt"]);
    assert_eq!(w.ns.stat(&p("/docs")).await.unwrap().id, moved.id);
    // Versions of replaced files are retained.
    let kept =
        w.ns.file_version(replaced.current_version.unwrap())
            .await
            .unwrap();
    assert_eq!(kept.size_bytes, 7);

    // File onto directory, and directory onto file.
    w.ns.create_dir(&p("/d")).await.unwrap();
    w.ns.create_dir(&p("/d/inner")).await.unwrap();
    w.ns.move_node(&p("/docs/x.txt"), &p("/d"), MoveMode::Replace)
        .await
        .unwrap();
    assert_eq!(w.ns.stat(&p("/d")).await.unwrap().kind, NodeKind::File);
    w.ns.move_node(&p("/docs"), &p("/d"), MoveMode::Replace)
        .await
        .unwrap();
    assert_eq!(w.ns.stat(&p("/d")).await.unwrap().kind, NodeKind::Directory);
    assert_eq!(names(&w.ns, "/").await, ["d"]);
}

#[tokio::test]
async fn replace_never_swallows_its_own_source() {
    let w = World::new().await;
    w.ns.create_dir(&p("/a")).await.unwrap();
    w.ns.create_dir(&p("/a/b")).await.unwrap();
    w.ns.create_dir(&p("/a/b/c")).await.unwrap();
    for (from, to) in [("/a/b", "/a"), ("/a/b/c", "/a")] {
        assert!(
            matches!(
                w.ns.move_node(&p(from), &p(to), MoveMode::Replace).await,
                Err(NamespaceError::DestinationContainsSource { .. })
            ),
            "{from} -> {to}"
        );
    }
    assert!(matches!(
        w.ns.move_node(&p("/a"), &p("/a/b/c"), MoveMode::Replace)
            .await,
        Err(NamespaceError::MoveIntoSelf { .. })
    ));
    // Onto itself: a no-op; a case-only rename still works.
    w.ns.move_node(&p("/a"), &p("/a"), MoveMode::Replace)
        .await
        .unwrap();
    w.ns.move_node(&p("/a"), &p("/A"), MoveMode::Replace)
        .await
        .unwrap();
    assert_eq!(names(&w.ns, "/").await, ["A"]);
    assert_eq!(names(&w.ns, "/A/b").await, ["c"]);
}

// ---------------------------------------------------------------- ETags and preconditions

#[tokio::test]
async fn etags_name_the_current_version_and_drive_preconditions() {
    let w = World::new().await;
    w.ns.create_dir(&p("/d")).await.unwrap();
    assert_eq!(w.ns.stat(&p("/d")).await.unwrap().etag, None);
    let first = put_file(&w.ns, "/f", 3).await;
    let etag = first.etag.unwrap();
    assert_eq!(etag.version, first.current_version.unwrap());
    assert_eq!(etag.committed_at_ms, i64::try_from(START_MS).unwrap());
    assert_eq!(ETag::parse(&etag.to_string()), Some(etag));
    assert_eq!(
        etag.to_string(),
        format!("\"{}.{}\"", etag.version.get(), START_MS)
    );
    for bad in [
        "",
        "\"\"",
        "W/\"1.2\"",
        "\"1.\"",
        "\".2\"",
        "\"1-2\"",
        "\"a.2\"",
        "1.2",
    ] {
        assert_eq!(ETag::parse(bad), None, "{bad:?}");
    }

    let commit = async |precondition| {
        let staged = w.ns.stage_version(1).await.unwrap();
        w.ns.commit_version(staged.id, &p("/f"), precondition).await
    };
    let stale_time = ETag {
        committed_at_ms: etag.committed_at_ms + 1,
        ..etag
    };
    for precondition in [
        CommitPrecondition::Matches(stale_time),
        CommitPrecondition::MustNotExist,
    ] {
        assert!(matches!(
            commit(precondition).await,
            Err(NamespaceError::PreconditionFailed { current, .. }) if current == Some(etag.version)
        ));
    }
    w.clock.advance(Duration::from_millis(5));
    let second = commit(CommitPrecondition::Matches(etag)).await.unwrap();
    let new_etag = second.etag.unwrap();
    assert_ne!(new_etag, etag);
    assert_eq!(new_etag.committed_at_ms, etag.committed_at_ms + 5);
    assert!(matches!(
        commit(CommitPrecondition::Matches(etag)).await,
        Err(NamespaceError::PreconditionFailed { .. })
    ));
    commit(CommitPrecondition::MustExist).await.unwrap();

    // On a missing file, only Any and MustNotExist commit.
    let missing = async |precondition| {
        let staged = w.ns.stage_version(1).await.unwrap();
        w.ns.commit_version(staged.id, &p("/new"), precondition)
            .await
    };
    for precondition in [
        CommitPrecondition::MustExist,
        CommitPrecondition::Matches(etag),
    ] {
        assert!(matches!(
            missing(precondition).await,
            Err(NamespaceError::PreconditionFailed { current: None, .. })
        ));
    }
    missing(CommitPrecondition::MustNotExist).await.unwrap();
}

// ---------------------------------------------------------------- fenced mutations

#[tokio::test]
async fn namespace_mutations_are_fenced_inside_the_transaction() {
    let w = World::new().await;
    w.tree().await;
    let ro = w.ro.actor(Vec::new());
    let read_only = |r: Result<_, NamespaceError>| {
        assert!(
            matches!(r, Err(NamespaceError::Fenced(FenceRejected::ReadOnly))),
            "{r:?}"
        );
    };
    read_only(w.ns.create_dir_as(&p("/new"), &ro).await.map(|_| ()));
    read_only(w.ns.delete_as(&p("/docs"), &ro).await.map(|_| ()));
    read_only(
        w.ns.move_node_as(&p("/docs"), &p("/moved"), MoveMode::NoReplace, &ro)
            .await
            .map(|_| ()),
    );

    // Revoked after authentication, before the change.
    let a = w.a.actor(Vec::new());
    w.ns.create_dir_as(&p("/new"), &a).await.unwrap();
    w.auth.revoke_device(w.a_id).await.unwrap();
    let invalid = |r: Result<_, NamespaceError>| {
        assert!(
            matches!(
                r,
                Err(NamespaceError::Fenced(FenceRejected::CredentialInvalid))
            ),
            "{r:?}"
        );
    };
    invalid(w.ns.create_dir_as(&p("/new2"), &a).await.map(|_| ()));
    invalid(w.ns.delete_as(&p("/docs"), &a).await.map(|_| ()));
    invalid(
        w.ns.move_node_as(&p("/docs"), &p("/moved"), MoveMode::NoReplace, &a)
            .await
            .map(|_| ()),
    );
    assert_eq!(names(&w.ns, "/").await, ["docs", "new", "other"]);
}

// ---------------------------------------------------------------- pool commits and copies

/// A content pool without accounts: enough for empty files, which have no
/// content to store.
async fn empty_pool(w: &World) -> Pool {
    let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([3; 32]));
    let wall = Arc::clone(&w.clock) as Arc<dyn WallClock>;
    Pool::open_with_clock(
        &w.t.store,
        keys,
        BackendSet::new(),
        PoolOptions::default(),
        wall,
    )
    .await
    .unwrap()
    .0
}

async fn empty_staged(pool: &Pool) -> FileVersionId {
    pool.write(&[], 0, &mut &b""[..]).await.unwrap().version
}

#[tokio::test]
async fn pool_commits_and_copies_honor_destination_locks_only() {
    let w = World::new().await;
    let pool = empty_pool(&w).await;
    w.ns.create_dir(&p("/docs")).await.unwrap();
    w.ns.create_dir(&p("/other")).await.unwrap();
    let first = empty_staged(&pool).await;
    pool.commit(first, &p("/docs/a.txt"), CommitPrecondition::Any)
        .await
        .unwrap();
    let token = w.lock(&w.a, "/docs", LockDepth::Infinity).await;
    let b = w.b.actor(Vec::new());

    let refused = empty_staged(&pool).await;
    let result = pool
        .commit_as(refused, &p("/docs/a.txt"), CommitPrecondition::Any, &b)
        .await;
    assert!(
        matches!(&result, Err(PoolError::Namespace(NamespaceError::Locked { path })) if *path == p("/docs")),
        "{result:?}"
    );
    pool.commit_as(
        refused,
        &p("/docs/a.txt"),
        CommitPrecondition::Any,
        &w.a.actor(vec![token.clone()]),
    )
    .await
    .unwrap();

    // Copying out of a locked tree is a read; copying into it is a write.
    pool.copy(
        &p("/docs"),
        &p("/other/docs"),
        MoveMode::NoReplace,
        CopyDepth::Infinity,
        &[],
        &b,
    )
    .await
    .unwrap();
    assert_eq!(names(&w.ns, "/other/docs").await, ["a.txt"]);
    let result = pool
        .copy(
            &p("/other/docs"),
            &p("/docs/copy"),
            MoveMode::NoReplace,
            CopyDepth::Infinity,
            &[],
            &b,
        )
        .await;
    assert!(
        matches!(
            &result,
            Err(PoolError::Namespace(NamespaceError::Locked { .. }))
        ),
        "{result:?}"
    );
    let ro = w.ro.actor(Vec::new());
    let result = pool
        .copy(
            &p("/docs"),
            &p("/ro-copy"),
            MoveMode::NoReplace,
            CopyDepth::Infinity,
            &[],
            &ro,
        )
        .await;
    assert!(
        matches!(&result, Err(PoolError::Fenced(FenceRejected::ReadOnly))),
        "{result:?}"
    );
    pool.copy(
        &p("/other/docs"),
        &p("/docs/copy"),
        MoveMode::NoReplace,
        CopyDepth::Infinity,
        &[],
        &w.a.actor(vec![token]),
    )
    .await
    .unwrap();
    assert_eq!(names(&w.ns, "/docs").await, ["a.txt", "copy"]);

    // Replacing a destination that has a lock inside it needs that token.
    let inner = w.lock(&w.a, "/other/docs/a.txt", LockDepth::Zero).await;
    let replace = async |actor: &Actor<'_>| {
        pool.copy(
            &p("/docs/copy"),
            &p("/other/docs"),
            MoveMode::Replace,
            CopyDepth::Infinity,
            &[],
            actor,
        )
        .await
    };
    let result = replace(&b).await;
    assert!(
        matches!(&result, Err(PoolError::Namespace(NamespaceError::Locked { path })) if *path == p("/other/docs/a.txt")),
        "{result:?}"
    );
    let outcome = replace(&w.a.actor(vec![inner])).await.unwrap();
    assert!(outcome.replaced);
    assert!(
        w.ns.locks_covering(&p("/other/docs/a.txt"))
            .await
            .unwrap()
            .is_empty()
    );
}

/// A fence that admits its first `passes` checks, then refuses.
struct FailsLater {
    passes: std::sync::atomic::AtomicUsize,
}

impl WriteFence for FailsLater {
    fn check<'c>(
        &'c self,
        _conn: &'c mut sqlx::SqliteConnection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), FenceRejected>> + Send + 'c>>
    {
        let left = self.passes.load(std::sync::atomic::Ordering::SeqCst);
        if left > 0 {
            self.passes
                .store(left - 1, std::sync::atomic::Ordering::SeqCst);
        }
        Box::pin(async move {
            if left > 0 {
                Ok(())
            } else {
                Err(FenceRejected::CredentialInvalid)
            }
        })
    }
}

#[tokio::test]
async fn a_copy_refused_when_publishing_abandons_what_it_staged() {
    let w = World::new().await;
    let pool = empty_pool(&w).await;
    w.ns.create_dir(&p("/src")).await.unwrap();
    for name in ["a", "b", "c"] {
        let v = empty_staged(&pool).await;
        pool.commit(v, &p(&format!("/src/{name}")), CommitPrecondition::Any)
            .await
            .unwrap();
    }
    let staged_versions = async || -> i64 {
        let raw = raw_pool(&w.t.dir.path().join("metadata.sqlite3")).await;
        let n = sqlx::query_scalar("SELECT COUNT(*) FROM file_versions WHERE state = 'staged'")
            .fetch_one(&raw)
            .await
            .unwrap();
        raw.close().await;
        n
    };
    let copy = async |fence: &FailsLater| {
        pool.copy(
            &p("/src"),
            &p("/dst"),
            MoveMode::NoReplace,
            CopyDepth::Infinity,
            &[],
            &Actor::fenced(fence),
        )
        .await
    };
    // Refused before the transfer: nothing staged at all.
    let early = FailsLater { passes: 0.into() };
    let result = copy(&early).await;
    assert!(
        matches!(
            result,
            Err(PoolError::Fenced(FenceRejected::CredentialInvalid))
        ),
        "{result:?}"
    );
    // Revoked during the transfer: the preflight passes, publishing does not.
    let late = FailsLater { passes: 1.into() };
    let result = copy(&late).await;
    assert!(
        matches!(
            result,
            Err(PoolError::Fenced(FenceRejected::CredentialInvalid))
        ),
        "{result:?}"
    );
    assert_eq!(
        staged_versions().await,
        0,
        "the three staged copies are abandoned"
    );
    assert!(matches!(
        w.ns.stat(&p("/dst")).await,
        Err(NamespaceError::NotFound(_))
    ));
}

#[tokio::test]
async fn a_copy_of_too_many_nodes_is_refused_before_any_transfer() {
    let w = World::new().await;
    let pool = empty_pool(&w).await;
    let root = w.ns.create_dir(&p("/big")).await.unwrap();
    let raw = raw_pool(&w.t.dir.path().join("metadata.sqlite3")).await;
    // 10 + 100 + 1,000 + 10,000 directories below /big.
    let (dirs, _) = bulk_tree(&raw, root.id.get(), 10, 4, 0).await;
    raw.close().await;
    assert_eq!(dirs, 11_110);
    let result = pool
        .copy(
            &p("/big"),
            &p("/copy"),
            MoveMode::NoReplace,
            CopyDepth::Infinity,
            &[],
            &Actor::system(),
        )
        .await;
    assert!(
        matches!(
            result,
            Err(PoolError::Namespace(NamespaceError::TooManyNodes {
                limit: MAX_COPY_NODES
            }))
        ),
        "{result:?}"
    );
    assert!(matches!(
        w.ns.stat(&p("/copy")).await,
        Err(NamespaceError::NotFound(_))
    ));
    // One level fewer fits.
    pool.copy(
        &p("/big/d0"),
        &p("/copy"),
        MoveMode::NoReplace,
        CopyDepth::Infinity,
        &[],
        &Actor::system(),
    )
    .await
    .unwrap();
    assert_eq!(names(&w.ns, "/copy").await.len(), 10);
}

#[tokio::test]
async fn live_locks_are_bounded_and_expired_ones_do_not_count() {
    let w = World::new().await;
    let root = w.ns.create_dir(&p("/many")).await.unwrap();
    let raw = raw_pool(&w.t.dir.path().join("metadata.sqlite3")).await;
    // 10 directories of 100 files each.
    let (_, files) = bulk_tree(&raw, root.id.get(), 10, 1, 100).await;
    raw.close().await;
    assert_eq!(files, 1000);
    let started = std::time::Instant::now();
    let minute = Some(Duration::from_secs(60));
    for d in 0..10 {
        for f in 0..100 {
            w.ns.lock(
                &p(&format!("/many/d{d}/f{f}")),
                request(LockDepth::Zero, minute),
                &w.a.actor(Vec::new()),
            )
            .await
            .unwrap();
        }
    }
    assert_eq!(w.ns.live_locks().await.unwrap().len(), MAX_LIVE_LOCKS);
    assert!(matches!(
        w.ns.lock(
            &p("/many"),
            request(LockDepth::Zero, None),
            &w.b.actor(Vec::new())
        )
        .await,
        Err(NamespaceError::TooManyLocks(MAX_LIVE_LOCKS))
    ));
    // A change checked against every live lock still finishes.
    match w.ns.delete_as(&p("/many"), &w.b.actor(Vec::new())).await {
        Err(NamespaceError::Locked { path }) => {
            assert_eq!(path.components().len(), 3, "{path}");
            assert_eq!(path.prefix(1), p("/many"));
        }
        other => panic!("{other:?}"),
    }
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(60), "{elapsed:?}");

    w.clock.advance(Duration::from_secs(61));
    w.ns.lock(
        &p("/many"),
        request(LockDepth::Zero, None),
        &w.b.actor(Vec::new()),
    )
    .await
    .unwrap();
    assert_eq!(w.ns.live_locks().await.unwrap().len(), 1);
}
