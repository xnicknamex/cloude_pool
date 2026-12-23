//! The WebDAV handler through the router, over local simulated accounts:
//! every method, the DAV-1 to DAV-5 gates (docs/rust-implementation.md),
//! locks across a restart, credential capabilities and revocation, and the
//! bound on concurrent downloads. No network: requests go straight into the
//! router; time is a fake wall clock; accounts are local folders behind the
//! fault wrapper.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine;
use cloude_pool::auth::{Auth, AuthPolicy, Capability, Password};
use cloude_pool::clock::{Clock, FakeClock, WallClock};
use cloude_pool::hosts::{Backend, Condition, Faults, FaultyBackend, LocalDiskConfig, Registry};
use cloude_pool::http::dav::{Dav, DavOptions};
use cloude_pool::http::{CSRF_HEADER, LoginLimiter, LoginLimits, SESSION_COOKIE, router};
use cloude_pool::namespace::{Actor, MirrorChoice};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions};
use common::{TestPool, data, metadata_path, p, raw_pool};
use futures_util::StreamExt;
use tower::ServiceExt;

const START_MS: u64 = 1_800_000_000_000;
const USER: &str = "owner";
const PASSWORD: &str = "correct horse battery staple";
const HOST: &str = "pool.test:8443";
const ORIGIN: &str = "https://pool.test:8443";
const KIB: usize = 1024;
/// Plaintext per stripe with four 64 KiB frames per stripe.
const STRIPE: usize = 256 * KIB;
const ACCOUNTS: usize = 5;

struct App {
    t: TestPool,
    _roots: tempfile::TempDir,
    clock: Arc<FakeClock>,
    auth: Auth,
    router: Router,
    faults: Vec<Arc<Faults>>,
    options: DavOptions,
    /// Basic credentials of a read-write device.
    rw: String,
    _cleanup: Cleanup,
}

/// `Dav::cleanup`, run beside the router as `serve` runs it, and stopped
/// with the app.
struct Cleanup(tokio::task::JoinHandle<()>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl App {
    async fn new() -> Self {
        Self::with(DavOptions::default()).await
    }

    async fn with(options: DavOptions) -> Self {
        let t = TestPool::new().await;
        let roots = tempfile::tempdir().unwrap();
        let registry = Registry::new(&t.store);
        let ledger = CapacityLedger::new(&t.store);
        let host = common::target_host(&t.store, "home").await;
        for i in 0..ACCOUNTS {
            let root = roots.path().join(format!("a{i}"));
            std::fs::create_dir_all(&root).unwrap();
            let mut config = LocalDiskConfig::new(root);
            config.quota_bytes = Some(1 << 30);
            config.max_objects = Some(100_000);
            config.max_object_bytes = Some(256 << 20);
            let account = registry
                .add_localdisk_account(host.id, &format!("a{i}"), config)
                .await
                .unwrap();
            let disk = registry.open_localdisk(&account).await.unwrap();
            ledger
                .record(
                    account.id,
                    &disk.quota().await.unwrap(),
                    &disk.capabilities(),
                )
                .await
                .unwrap();
        }
        let clock = Arc::new(FakeClock::new(START_MS));
        let (auth, router, faults, cleanup) = serve(&t, &clock, options).await;
        auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
            .await
            .unwrap();
        let mut app = Self {
            t,
            _roots: roots,
            clock,
            auth,
            router,
            faults,
            options,
            rw: String::new(),
            _cleanup: cleanup,
        };
        app.rw = app.device(Capability::ReadWrite).await;
        app
    }

    /// Closes everything and opens it again from disk, like a daemon
    /// restart: the pool recovers, locks and credentials persist.
    async fn restart(self) -> Self {
        let Self {
            t,
            _roots,
            clock,
            options,
            rw,
            ..
        } = self;
        let t = t.restart().await;
        let (auth, router, faults, cleanup) = serve(&t, &clock, options).await;
        Self {
            t,
            _roots,
            clock,
            auth,
            router,
            faults,
            options,
            rw,
            _cleanup: cleanup,
        }
    }

    async fn device(&self, capability: Capability) -> String {
        let created = self
            .auth
            .create_device("laptop", capability, None)
            .await
            .unwrap();
        basic(&created.password.to_text())
    }

    fn all_faults(&self, f: impl Fn(&Faults)) {
        for faults in &self.faults {
            f(faults);
        }
    }

    async fn raw(&self, request: Request<Body>) -> axum::response::Response {
        self.router.clone().oneshot(request).await.unwrap()
    }

    async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.raw(request).await;
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, 64 << 20).await.unwrap();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: bytes.to_vec(),
        }
    }

    /// A request with the read-write device's credentials.
    fn req(&self, method: &str, path: &str) -> axum::http::request::Builder {
        request(method, path).header(header::AUTHORIZATION, &self.rw)
    }

    async fn put(&self, path: &str, bytes: &[u8]) -> Reply {
        self.send(
            self.req("PUT", path)
                .header(header::CONTENT_LENGTH, bytes.len())
                .body(Body::from(bytes.to_vec()))
                .unwrap(),
        )
        .await
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(self.req("GET", path).body(Body::empty()).unwrap())
            .await
    }

    async fn simple(&self, method: &str, path: &str) -> Reply {
        self.send(self.req(method, path).body(Body::empty()).unwrap())
            .await
    }

    async fn mkcol(&self, path: &str) -> Reply {
        self.simple("MKCOL", path).await
    }

    async fn transfer(&self, method: &str, from: &str, to: &str, overwrite: Option<&str>) -> Reply {
        let mut builder = self
            .req(method, from)
            .header("destination", format!("{ORIGIN}{to}"));
        if let Some(value) = overwrite {
            builder = builder.header("overwrite", value);
        }
        self.send(builder.body(Body::empty()).unwrap()).await
    }

    async fn lock(&self, path: &str, credentials: &str, depth: &str) -> Reply {
        self.send(
            request("LOCK", path)
                .header(header::AUTHORIZATION, credentials)
                .header("depth", depth)
                .header("timeout", "Second-600")
                .body(Body::from(LOCKINFO))
                .unwrap(),
        )
        .await
    }

    async fn propfind(&self, path: &str, depth: &str, body: &'static str) -> Reply {
        self.send(
            self.req("PROPFIND", path)
                .header("depth", depth)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    }

    /// Versions in `state` ('staged', 'committed', 'abandoned').
    async fn versions_in(&self, state: &str) -> i64 {
        let raw = raw_pool(&metadata_path(self.t.dir.path())).await;
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_versions WHERE state = ?")
            .bind(state)
            .fetch_one(&raw)
            .await
            .unwrap();
        raw.close().await;
        n
    }
}

/// Opens the pool, the WebDAV service, and the router on `t`.
async fn serve(
    t: &TestPool,
    clock: &Arc<FakeClock>,
    options: DavOptions,
) -> (Auth, Router, Vec<Arc<Faults>>, Cleanup) {
    let wall = Arc::clone(clock) as Arc<dyn WallClock>;
    let auth = Auth::new(&t.store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
    let registry = Registry::new(&t.store);
    let mut set = BackendSet::new();
    let mut faults = Vec::new();
    for host in registry.hosts().await.unwrap() {
        for account in registry.accounts(host.id).await.unwrap() {
            let disk = registry.open_localdisk(&account).await.unwrap();
            let faulty = FaultyBackend::new(disk, Arc::clone(clock) as Arc<dyn Clock>);
            faults.push(faulty.faults());
            set.insert(account.id, Arc::new(faulty));
        }
    }
    let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
    let pool_options = PoolOptions {
        frames_per_stripe: Some(4),
        read_window_frames: 1,
        read_ahead: 1,
        ..PoolOptions::default()
    };
    let (pool, _) = Pool::open_with_clock(&t.store, keys, set, pool_options, Arc::clone(&wall))
        .await
        .unwrap();
    let dav = Dav::new(&t.store, pool, Arc::clone(&wall), options);
    let mirrors = Arc::new(
        cloude_pool::mirrors::Mirrors::open(&t.store, dav.shared_pool())
            .await
            .unwrap(),
    );
    let cleanup = Cleanup(tokio::spawn(dav.cleanup()));
    let limiter = LoginLimiter::new(LoginLimits::default(), Arc::clone(clock) as Arc<dyn Clock>);
    let router = router(
        auth.clone(),
        wall,
        limiter,
        cloude_pool::http::AccountAdmin::new(&t.store, cloude_pool::plugins::PluginSet::builtin()),
        Some((dav, mirrors)),
        None,
    );
    (auth, router, faults, cleanup)
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|v| v.to_str().unwrap())
    }

    fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    fn etag(&self) -> String {
        self.header("etag").expect("an ETag").to_owned()
    }
}

fn request(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path)
        .header(header::HOST, HOST)
}

fn basic(password: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{password}"))
    )
}

const LOCKINFO: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
    <D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/></D:lockscope>\
    <D:locktype><D:write/></D:locktype><D:owner><D:href>mailto:me@example.test</D:href>\
    </D:owner></D:lockinfo>";

fn lock_token(reply: &Reply) -> String {
    let value = reply.header("lock-token").expect("a Lock-Token header");
    value
        .strip_prefix('<')
        .and_then(|v| v.strip_suffix('>'))
        .unwrap()
        .to_owned()
}

fn assert_unavailable(reply: &Reply, context: &str) {
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{context}: {}",
        String::from_utf8_lossy(&reply.body)
    );
    assert!(reply.header("retry-after").is_some(), "{context}");
}

// ---------------------------------------------------------------- methods

#[tokio::test]
async fn files_and_collections_round_trip() {
    let app = App::new().await;
    let options = app.simple("OPTIONS", "/dav/").await;
    assert_eq!(options.status, StatusCode::OK);
    assert_eq!(options.header("dav"), Some("1, 2"));
    assert!(options.header("allow").unwrap().contains("PROPFIND"));

    assert_eq!(app.mkcol("/dav/docs").await.status, StatusCode::CREATED);
    assert_eq!(
        app.mkcol("/dav/docs").await.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(app.mkcol("/dav/no/such").await.status, StatusCode::CONFLICT);
    let with_body = app
        .send(
            app.req("MKCOL", "/dav/body")
                .header("content-length", 5)
                .body(Body::from("<x/>!"))
                .unwrap(),
        )
        .await;
    assert_eq!(with_body.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(app.t.ns.stat(&p("/body")).await.is_err());

    let first = data(3 * STRIPE as u64 + 123, 1);
    let created = app.put("/dav/docs/a.bin", &first).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let etag1 = created.etag();
    let got = app.get("/dav/docs/a.bin").await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.body, first);
    assert_eq!(got.etag(), etag1);
    assert_eq!(
        got.header("content-length"),
        Some(first.len().to_string().as_str())
    );

    // HEAD: the same headers, no body, no read.
    let head = app.simple("HEAD", "/dav/docs/a.bin").await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(head.body.is_empty());
    assert_eq!(head.etag(), etag1);

    // Ranges, If-Range, If-None-Match.
    let range = app
        .send(
            app.req("GET", "/dav/docs/a.bin")
                .header("range", "bytes=262140-262150")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(range.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(range.body, &first[262_140..262_151]);
    assert_eq!(
        range.header("content-range"),
        Some(format!("bytes 262140-262150/{}", first.len()).as_str())
    );
    let beyond = app
        .send(
            app.req("GET", "/dav/docs/a.bin")
                .header("range", format!("bytes={}-", first.len()))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(beyond.status, StatusCode::RANGE_NOT_SATISFIABLE);
    let unchanged = app
        .send(
            app.req("GET", "/dav/docs/a.bin")
                .header("if-none-match", &etag1)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
    assert!(unchanged.body.is_empty());

    // Overwrite: 204, a new ETag, the new content.
    app.clock.advance(Duration::from_secs(1));
    let second = data(1000, 2);
    let replaced = app.put("/dav/docs/a.bin", &second).await;
    assert_eq!(replaced.status, StatusCode::NO_CONTENT);
    assert_ne!(replaced.etag(), etag1);
    assert_eq!(app.get("/dav/docs/a.bin").await.body, second);

    // An empty file.
    assert_eq!(
        app.put("/dav/docs/empty", b"").await.status,
        StatusCode::CREATED
    );
    let empty = app.get("/dav/docs/empty").await;
    assert_eq!(empty.status, StatusCode::OK);
    assert!(empty.body.is_empty());

    // A collection has no GET body; PUT onto one is refused.
    assert_eq!(
        app.get("/dav/docs").await.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        app.put("/dav/docs", b"x").await.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        app.put("/dav/none/x", b"x").await.status,
        StatusCode::CONFLICT
    );

    // DELETE removes the subtree.
    assert_eq!(
        app.simple("DELETE", "/dav/docs").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.get("/dav/docs/a.bin").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.simple("DELETE", "/dav/docs").await.status,
        StatusCode::NOT_FOUND
    );
    assert!(app.t.ns.stat(&p("/docs")).await.is_err());
}

#[tokio::test]
async fn put_needs_a_declared_length_and_honors_conditions() {
    let app = App::new().await;
    // Chunked (no length) is refused before anything is read (owner
    // decision: 411).
    let chunked = app
        .send(
            app.req("PUT", "/dav/c")
                .body(Body::from_stream(futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from_static(b"abc"))
                })))
                .unwrap(),
        )
        .await;
    assert_eq!(chunked.status, StatusCode::LENGTH_REQUIRED);
    // X-Expected-Entity-Length stands in for a missing Content-Length.
    let expected = app
        .send(
            app.req("PUT", "/dav/c")
                .header("x-expected-entity-length", "3")
                .body(Body::from_stream(futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from_static(b"abc"))
                })))
                .unwrap(),
        )
        .await;
    assert_eq!(expected.status, StatusCode::CREATED);
    let etag = expected.etag();
    // Partial PUT is refused.
    let partial = app
        .send(
            app.req("PUT", "/dav/c")
                .header("content-length", "1")
                .header("content-range", "bytes 0-0/3")
                .body(Body::from("z"))
                .unwrap(),
        )
        .await;
    assert_eq!(partial.status, StatusCode::BAD_REQUEST);

    let conditional = |name: &'static str, value: String, bytes: &'static [u8]| {
        app.req("PUT", "/dav/c")
            .header(name, value)
            .header("content-length", bytes.len())
            .body(Body::from(bytes))
            .unwrap()
    };
    let r = app
        .send(conditional("if-none-match", "*".into(), b"new"))
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);
    let r = app
        .send(conditional("if-match", "\"1.1\"".into(), b"new"))
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(app.get("/dav/c").await.body, b"abc");
    let r = app
        .send(conditional("if-match", etag.clone(), b"new"))
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    // The old ETag no longer matches.
    let r = app.send(conditional("if-match", etag, b"old")).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(app.get("/dav/c").await.body, b"new");
    let r = app
        .send(
            app.req("PUT", "/dav/d")
                .header("if-none-match", "*")
                .header("content-length", "1")
                .body(Body::from("d"))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(app.versions_in("staged").await, 0);
}

#[tokio::test]
async fn propfind_lists_properties_one_level_and_refuses_infinity() {
    let app = App::new().await;
    app.mkcol("/dav/d").await;
    app.put("/dav/d/a%20b.txt", b"hello").await;
    app.put("/dav/d/x&y", b"amp").await;
    app.mkcol("/dav/d/sub").await;

    let zero = app.propfind("/dav/d/a%20b.txt", "0", "").await;
    assert_eq!(zero.status, StatusCode::MULTI_STATUS);
    let text = zero.text();
    assert!(text.contains("<D:href>/dav/d/a%20b.txt</D:href>"), "{text}");
    assert!(text.contains("<D:getcontentlength>5</D:getcontentlength>"));
    assert!(text.contains("<D:resourcetype/>"));
    assert!(text.contains("<D:getetag>&quot;"), "{text}");
    assert!(text.contains("<D:supportedlock>"));

    let one = app.propfind("/dav/d/", "1", "").await;
    assert_eq!(one.status, StatusCode::MULTI_STATUS);
    let text = one.text();
    assert_eq!(text.matches("<D:response>").count(), 4, "{text}");
    assert!(text.contains("<D:href>/dav/d/</D:href>"));
    assert!(text.contains("<D:href>/dav/d/sub/</D:href>"));
    assert!(text.contains("<D:href>/dav/d/x%26y</D:href>"), "{text}");
    assert!(
        text.contains("<D:displayname>x&amp;y</D:displayname>"),
        "{text}"
    );
    assert!(text.contains("<D:collection/>"));
    assert!(text.ends_with("</D:multistatus>"));

    // Named properties: known ones found, unknown ones 404.
    let named = app
        .propfind(
            "/dav/d/sub",
            "0",
            "<?xml version=\"1.0\"?><propfind xmlns=\"DAV:\" xmlns:z=\"urn:z\">\
             <prop><resourcetype/><getcontentlength/><z:color/></prop></propfind>",
        )
        .await;
    let text = named.text();
    assert!(text.contains("<D:resourcetype><D:collection/></D:resourcetype>"));
    assert!(text.contains("HTTP/1.1 404 Not Found"), "{text}");
    assert!(text.contains("<color xmlns=\"urn:z\"/>"), "{text}");

    let names = app
        .propfind(
            "/dav/d/sub",
            "0",
            "<propfind xmlns=\"DAV:\"><propname/></propfind>",
        )
        .await;
    assert!(names.text().contains("<D:getlastmodified/>"));

    let infinite = app.propfind("/dav/d", "infinity", "").await;
    assert_eq!(infinite.status, StatusCode::FORBIDDEN);
    assert!(infinite.text().contains("propfind-finite-depth"));
    let missing = app.propfind("/dav/nothing", "0", "").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let hostile = app
        .propfind(
            "/dav/d",
            "0",
            "<!DOCTYPE x [<!ENTITY a \"b\">]><propfind xmlns=\"DAV:\"/>",
        )
        .await;
    assert_eq!(hostile.status, StatusCode::BAD_REQUEST);

    // PROPPATCH: nothing is stored, every property is refused.
    let patch = app
        .send(
            app.req("PROPPATCH", "/dav/d/sub")
                .body(Body::from(
                    "<propertyupdate xmlns=\"DAV:\" xmlns:z=\"urn:z\"><set><prop>\
                     <z:color>red</z:color></prop></set></propertyupdate>",
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(patch.status, StatusCode::MULTI_STATUS);
    assert!(patch.text().contains("HTTP/1.1 403 Forbidden"));
}

#[tokio::test]
async fn propfind_streams_large_listings_page_by_page() {
    let app = App::new().await;
    app.t.ns.create_dir(&p("/big")).await.unwrap();
    for i in 0..1100 {
        app.t
            .ns
            .create_dir(&p(&format!("/big/d{i:04}")))
            .await
            .unwrap();
    }
    let reply = app.propfind("/dav/big", "1", "").await;
    assert_eq!(reply.status, StatusCode::MULTI_STATUS);
    let text = reply.text();
    assert_eq!(text.matches("<D:response>").count(), 1101);
    assert_eq!(text.matches("<?xml").count(), 1);
    assert_eq!(text.matches("</D:multistatus>").count(), 1);
    assert!(text.contains("/dav/big/d1099/"));
}

#[tokio::test]
async fn paths_and_destinations_are_checked() {
    let app = App::new().await;
    app.put("/dav/a", b"a").await;
    // An encoded separator is not a name character.
    assert_eq!(app.get("/dav/x%2Fa").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(app.get("/dav/%FF").await.status, StatusCode::BAD_REQUEST);
    // A destination on another server, or outside /dav.
    for destination in [
        "https://evil.test/dav/b".to_owned(),
        format!("{ORIGIN}/admin/b"),
        "ftp://pool.test:8443/dav/b".to_owned(),
    ] {
        let reply = app
            .send(
                app.req("COPY", "/dav/a")
                    .header("destination", destination.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{destination}");
    }
    let missing = app
        .send(app.req("MOVE", "/dav/a").body(Body::empty()).unwrap())
        .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    // A path-only destination is on this server.
    let relative = app
        .send(
            app.req("COPY", "/dav/a")
                .header("destination", "/dav/b%20c")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(relative.status, StatusCode::CREATED);
    assert_eq!(app.get("/dav/b%20c").await.body, b"a");
    // Into itself.
    app.mkcol("/dav/dir").await;
    let into = app.transfer("MOVE", "/dav/dir", "/dav/dir/sub", None).await;
    assert_eq!(into.status, StatusCode::FORBIDDEN);
    let same = app.transfer("MOVE", "/dav/a", "/dav/a", None).await;
    assert_eq!(same.status, StatusCode::FORBIDDEN);
    // A missing source is 404, a missing destination parent 409.
    for method in ["MOVE", "COPY"] {
        let gone = app.transfer(method, "/dav/nothing", "/dav/b", None).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND, "{method}");
        let orphan = app.transfer(method, "/dav/a", "/dav/none/b", None).await;
        assert_eq!(orphan.status, StatusCode::CONFLICT, "{method}");
    }
}

/// A case-sensitive client (a Linux mount) may hold `Readme.md` and
/// `README.md` apart; the server refuses a change naming an existing entry
/// in another case (409) instead of replacing or deleting it (ADR 0011,
/// M3-4).
#[tokio::test]
async fn changes_naming_an_entry_in_another_case_are_refused() {
    let app = App::new().await;
    assert_eq!(
        app.put("/dav/README.md", b"original").await.status,
        StatusCode::CREATED
    );
    assert_eq!(app.mkcol("/dav/Docs").await.status, StatusCode::CREATED);
    app.put("/dav/other", b"other").await;
    let conflict = |reply: Reply, what: &str| {
        assert_eq!(
            reply.status,
            StatusCode::CONFLICT,
            "{what}: {}",
            reply.text()
        );
    };
    conflict(app.put("/dav/Readme.md", b"replaced?").await, "PUT");
    // Refused before the upload: a body that would fail is never read.
    let failing = futures_util::stream::iter([Err::<Bytes, _>(std::io::Error::other("unread"))]);
    let early = app
        .send(
            app.req("PUT", "/dav/README.MD")
                .header(header::CONTENT_LENGTH, 1 << 20)
                .body(Body::from_stream(failing))
                .unwrap(),
        )
        .await;
    conflict(early, "PUT before its body");
    conflict(app.put("/dav/DOCS/new", b"x").await, "PUT into a parent");
    conflict(app.mkcol("/dav/docs/sub").await, "MKCOL into a parent");
    for method in ["MOVE", "COPY"] {
        for overwrite in [None, Some("T")] {
            conflict(
                app.transfer(method, "/dav/other", "/dav/readme.MD", overwrite)
                    .await,
                method,
            );
        }
        conflict(
            app.transfer(method, "/dav/other", "/dav/DOCS/other", None)
                .await,
            method,
        );
    }
    // Nothing changed, and the refused upload left no staged version.
    assert_eq!(app.get("/dav/README.md").await.body, b"original");
    assert_eq!(app.versions_in("staged").await, 0);
    assert_eq!(app.versions_in("committed").await, 2);

    // Deletes and move sources need the stored spelling too: rclone sends
    // a DELETE of the refused name after a failed upload.
    conflict(app.simple("DELETE", "/dav/Readme.md").await, "DELETE");
    conflict(
        app.simple("DELETE", "/dav/docs").await,
        "DELETE a directory",
    );
    conflict(
        app.transfer("MOVE", "/dav/readme.md", "/dav/new-name", None)
            .await,
        "MOVE source",
    );
    assert_eq!(app.get("/dav/README.md").await.body, b"original");

    // Reads still find it in any case; the stored spelling writes; a
    // case-only rename of the entry itself is a MOVE.
    assert_eq!(app.get("/dav/readme.md").await.body, b"original");
    assert_eq!(
        app.put("/dav/README.md", b"second").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.put("/dav/Docs/new", b"x").await.status,
        StatusCode::CREATED
    );
    let renamed = app
        .transfer("MOVE", "/dav/README.md", "/dav/Readme.md", None)
        .await;
    assert_eq!(renamed.status, StatusCode::CREATED);
    assert_eq!(app.get("/dav/Readme.md").await.body, b"second");
}

/// A body of `chunks` KiB that counts what the server read of it.
fn counted_body(chunks: usize) -> (Body, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let read = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&read);
    let stream = futures_util::stream::iter(0..chunks).map(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from_static(&[0; KIB]))
    });
    (Body::from_stream(stream), read)
}

/// A refused upload is answered after the rest of its body was read, so
/// that the client receives the answer instead of a reset connection
/// (lingering close, ADR 0011 section 4). Not for a client still waiting
/// for `100 Continue`, and not before authentication.
#[tokio::test]
async fn refused_uploads_read_the_rest_of_the_body_before_answering() {
    use std::sync::atomic::Ordering;
    let app = App::new().await;
    app.put("/dav/README.md", b"original").await;
    let ro = app.device(Capability::ReadOnly).await;
    let chunks = 512;
    let put = |path: &str, credentials: Option<&str>, expect: bool, len: u64| {
        let (body, read) = counted_body(chunks);
        let mut builder = request("PUT", path).header(header::CONTENT_LENGTH, len);
        if let Some(credentials) = credentials {
            builder = builder.header(header::AUTHORIZATION, credentials);
        }
        if expect {
            builder = builder.header(header::EXPECT, "100-continue");
        }
        (builder.body(body).unwrap(), read)
    };
    let len = (chunks * KIB) as u64;
    let cases = [
        // (path, credentials, Expect, declared length, status, chunks read)
        (
            "/dav/Readme.md",
            Some(app.rw.as_str()),
            false,
            len,
            StatusCode::CONFLICT,
            chunks,
        ),
        (
            "/dav/x",
            Some(ro.as_str()),
            false,
            len,
            StatusCode::FORBIDDEN,
            chunks,
        ),
        // Declared larger than the accounts hold: refused before reading.
        (
            "/dav/big",
            Some(app.rw.as_str()),
            false,
            64 << 30,
            StatusCode::INSUFFICIENT_STORAGE,
            chunks,
        ),
        (
            "/dav/Readme.md",
            Some(app.rw.as_str()),
            true,
            len,
            StatusCode::CONFLICT,
            0,
        ),
        (
            "/dav/x",
            Some(ro.as_str()),
            true,
            len,
            StatusCode::FORBIDDEN,
            0,
        ),
        ("/dav/x", None, false, len, StatusCode::UNAUTHORIZED, 0),
        // Refused after reading began (more body than declared): the rest
        // is read even though the client sent Expect, since hyper has
        // already sent it `100 Continue`.
        (
            "/dav/over",
            Some(app.rw.as_str()),
            true,
            64 * KIB as u64,
            StatusCode::BAD_REQUEST,
            chunks,
        ),
    ];
    for (path, credentials, expect, declared, status, expected) in cases {
        let (request, read) = put(path, credentials, expect, declared);
        let reply = app.send(request).await;
        let what = format!(
            "{path} expect={expect} credentials={}",
            credentials.is_some()
        );
        assert_eq!(reply.status, status, "{what}: {}", reply.text());
        assert_eq!(read.load(Ordering::SeqCst), expected, "{what}");
    }
    assert_eq!(app.get("/dav/README.md").await.body, b"original");
    assert_eq!(app.versions_in("staged").await, 0);
}

/// rclone deletes the target after a failed or cancelled upload. The
/// server keeps the version the failed PUT tried to replace, so that
/// cleanup DELETE from the same device is refused for a while (owner
/// decision, ADR 0011 M3-4).
#[tokio::test]
async fn a_failed_upload_keeps_its_version_from_the_cleanup_delete() {
    let app = App::new().await;
    let other = app.device(Capability::ReadWrite).await;
    for path in ["/dav/a", "/dav/b", "/dav/c", "/dav/d", "/dav/e"] {
        assert_eq!(app.put(path, b"v1").await.status, StatusCode::CREATED);
    }
    let fail = |path: &'static str| {
        // Shorter than declared: the upload fails, nothing is committed.
        app.send(
            app.req("PUT", path)
                .header(header::CONTENT_LENGTH, 100)
                .body(Body::from(&b"short"[..]))
                .unwrap(),
        )
    };
    let delete_as = |path: &str, credentials: &str| {
        app.send(
            request("DELETE", path)
                .header(header::AUTHORIZATION, credentials)
                .body(Body::empty())
                .unwrap(),
        )
    };
    for path in ["/dav/a", "/dav/b", "/dav/c", "/dav/d"] {
        assert!(fail(path).await.status.is_client_error(), "{path}");
    }
    // A cancelled upload: the client goes away mid-body and the handler is
    // dropped without answering.
    let endless = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
    let cancelled = tokio::time::timeout(
        Duration::from_millis(200),
        app.send(
            app.req("PUT", "/dav/e")
                .header(header::CONTENT_LENGTH, 1 << 20)
                .body(Body::from_stream(endless))
                .unwrap(),
        ),
    )
    .await;
    assert!(cancelled.is_err(), "the upload never finishes");

    // The cleanup DELETE is refused and the old version stays.
    for path in ["/dav/a", "/dav/e"] {
        let refused = app.simple("DELETE", path).await;
        assert_eq!(refused.status, StatusCode::CONFLICT, "{path}");
        assert_eq!(app.get(path).await.body, b"v1", "{path}");
    }
    // Not after a later successful upload by the same device ...
    assert_eq!(
        app.put("/dav/b", b"v2").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.simple("DELETE", "/dav/b").await.status,
        StatusCode::NO_CONTENT
    );
    // ... nor once another credential has committed a newer version ...
    let newer = app
        .send(
            request("PUT", "/dav/c")
                .header(header::AUTHORIZATION, &other)
                .header(header::CONTENT_LENGTH, 2)
                .body(Body::from(&b"v2"[..]))
                .unwrap(),
        )
        .await;
    assert_eq!(newer.status, StatusCode::NO_CONTENT);
    assert_eq!(
        app.simple("DELETE", "/dav/c").await.status,
        StatusCode::NO_CONTENT
    );
    // ... nor for another credential ...
    assert_eq!(
        delete_as("/dav/d", &other).await.status,
        StatusCode::NO_CONTENT
    );
    // ... nor after the window.
    app.clock
        .advance(cloude_pool::http::dav::FAILED_UPLOAD_WINDOW);
    assert_eq!(
        app.simple("DELETE", "/dav/a").await.status,
        StatusCode::NO_CONTENT
    );
    // A failed upload of a new file protects nothing.
    assert!(fail("/dav/new").await.status.is_client_error());
    assert_eq!(
        app.simple("DELETE", "/dav/new").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn copy_re_encodes_and_move_renames() {
    let app = App::new().await;
    app.mkcol("/dav/src").await;
    let bytes = data(STRIPE as u64 + 7, 3);
    app.put("/dav/src/f", &bytes).await;
    app.mkcol("/dav/src/empty").await;

    let copied = app.transfer("COPY", "/dav/src", "/dav/dst", None).await;
    assert_eq!(copied.status, StatusCode::CREATED);
    assert_eq!(app.get("/dav/dst/f").await.body, bytes);
    assert!(app.t.ns.stat(&p("/dst/empty")).await.is_ok());
    // Depth 0 copies the collection alone.
    let shallow = app
        .send(
            app.req("COPY", "/dav/src")
                .header("destination", format!("{ORIGIN}/dav/shallow"))
                .header("depth", "0")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(shallow.status, StatusCode::CREATED);
    assert_eq!(common::names(&app.t.ns, "/shallow").await.len(), 0);

    let moved = app.transfer("MOVE", "/dav/src/f", "/dav/g", None).await;
    assert_eq!(moved.status, StatusCode::CREATED);
    assert_eq!(app.get("/dav/g").await.body, bytes);
    assert_eq!(app.get("/dav/src/f").await.status, StatusCode::NOT_FOUND);
    // A case-only rename is a real move.
    let renamed = app.transfer("MOVE", "/dav/g", "/dav/G", None).await;
    assert_eq!(renamed.status, StatusCode::CREATED);
    assert!(
        common::names(&app.t.ns, "/")
            .await
            .contains(&"G".to_owned())
    );
    let depth = app
        .send(
            app.req("MOVE", "/dav/G")
                .header("destination", format!("{ORIGIN}/dav/h"))
                .header("depth", "0")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(depth.status, StatusCode::BAD_REQUEST);
    assert_eq!(app.versions_in("staged").await, 0);
}

// ---------------------------------------------------------------- DAV-1

#[tokio::test]
async fn dav1_failed_uploads_keep_the_old_version_and_never_succeed_early() {
    let app = App::new().await;
    let old = data(2 * STRIPE as u64, 4);
    app.put("/dav/f", &old).await;
    let etag = app.get("/dav/f").await.etag();

    // The body ends before its declared length (an interrupted upload).
    let short = app
        .send(
            app.req("PUT", "/dav/f")
                .header("content-length", 3 * STRIPE)
                .body(Body::from(data(STRIPE as u64, 5)))
                .unwrap(),
        )
        .await;
    assert_eq!(short.status, StatusCode::BAD_REQUEST);
    // The body runs past its declared length.
    let long = app
        .send(
            app.req("PUT", "/dav/f")
                .header("content-length", 10)
                .body(Body::from(data(STRIPE as u64, 6)))
                .unwrap(),
        )
        .await;
    assert_eq!(long.status, StatusCode::BAD_REQUEST);
    // The body fails mid-way (the client went away).
    let broken = app
        .send(
            app.req("PUT", "/dav/f")
                .header("content-length", 2 * STRIPE)
                .body(Body::from_stream(futures_util::stream::iter([
                    Ok(Bytes::from(data(STRIPE as u64, 7))),
                    Err(std::io::Error::other("connection reset")),
                ])))
                .unwrap(),
        )
        .await;
    assert_eq!(broken.status, StatusCode::BAD_REQUEST);
    let got = app.get("/dav/f").await;
    assert_eq!(got.body, old);
    assert_eq!(got.etag(), etag);
    assert_eq!(app.versions_in("staged").await, 0);
    assert_eq!(app.versions_in("committed").await, 1);
}

#[tokio::test]
async fn dav1_a_commit_refused_at_the_end_keeps_the_old_version() {
    let app = App::new().await;
    let old = data(1000, 8);
    let laptop = app
        .auth
        .create_device("phone", Capability::ReadWrite, None)
        .await
        .unwrap();
    let phone = basic(&laptop.password.to_text());
    app.put("/dav/f", &old).await;

    // The upload streams through a channel; the device is revoked after
    // the handler has started consuming the body, before it ends.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let upload = app.send(
        request("PUT", "/dav/f")
            .header(header::AUTHORIZATION, &phone)
            .header("content-length", 3 * STRIPE)
            .body(body)
            .unwrap(),
    );
    let feed = async {
        for i in 0..3 {
            tx.send(Ok(Bytes::from(data(STRIPE as u64, 10 + i))))
                .await
                .unwrap();
            if i == 1 {
                // Chunk 0 was taken, so the handler is past its preflight.
                app.auth.revoke_device(laptop.device.id).await.unwrap();
            }
        }
        drop(tx);
    };
    let (reply, ()) = tokio::join!(upload, feed);
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
    assert!(reply.header("www-authenticate").is_some());
    assert_eq!(app.get("/dav/f").await.body, old);
    assert_eq!(app.versions_in("staged").await, 0);

    // A commit refused by a lock taken during the upload, likewise.
    let other = app.device(Capability::ReadWrite).await;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let upload = app.send(
        app.req("PUT", "/dav/f")
            .header("content-length", 2 * STRIPE)
            .body(body)
            .unwrap(),
    );
    let feed = async {
        tx.send(Ok(Bytes::from(data(STRIPE as u64, 20))))
            .await
            .unwrap();
        tx.send(Ok(Bytes::from(data(STRIPE as u64, 21))))
            .await
            .unwrap();
        let locked = app.lock("/dav/f", &other, "0").await;
        assert_eq!(locked.status, StatusCode::OK, "{}", locked.text());
        drop(tx);
    };
    let (reply, ()) = tokio::join!(upload, feed);
    assert_eq!(reply.status, StatusCode::LOCKED, "{}", reply.text());
    assert_eq!(app.get("/dav/f").await.body, old);
    assert_eq!(app.versions_in("staged").await, 0);
}

#[tokio::test]
async fn put_preconditions_hold_at_commit_not_only_at_the_start() {
    let app = App::new().await;
    let etag = app.put("/dav/f", b"v1").await.etag();
    // An upload conditional on v1 streams while another write lands.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let upload = app.send(
        app.req("PUT", "/dav/f")
            .header("if-match", &etag)
            .header("content-length", 2 * STRIPE)
            .body(body)
            .unwrap(),
    );
    let feed = async {
        tx.send(Ok(Bytes::from(data(STRIPE as u64, 60))))
            .await
            .unwrap();
        tx.send(Ok(Bytes::from(data(STRIPE as u64, 61))))
            .await
            .unwrap();
        app.clock.advance(Duration::from_secs(1));
        assert_eq!(
            app.put("/dav/f", b"v2").await.status,
            StatusCode::NO_CONTENT
        );
        drop(tx);
    };
    let (reply, ()) = tokio::join!(upload, feed);
    assert_eq!(reply.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(app.get("/dav/f").await.body, b"v2");
    assert_eq!(app.versions_in("staged").await, 0);
}

/// An ETag condition in the `If` header pins the file like `If-Match`
/// does: a PUT conditional on it fails at commit if another write landed
/// while it uploaded, and COPY and MOVE honor their conditions.
#[tokio::test]
async fn if_header_etag_conditions_hold_at_commit_too() {
    let app = App::new().await;
    let etag = app.put("/dav/f", b"v1").await.etag();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let upload = app.send(
        app.req("PUT", "/dav/f")
            .header("if", format!("([{etag}])"))
            .header("content-length", 2 * STRIPE)
            .body(body)
            .unwrap(),
    );
    let feed = async {
        tx.send(Ok(Bytes::from(data(STRIPE as u64, 62))))
            .await
            .unwrap();
        tx.send(Ok(Bytes::from(data(STRIPE as u64, 63))))
            .await
            .unwrap();
        app.clock.advance(Duration::from_secs(1));
        assert_eq!(
            app.put("/dav/f", b"v2").await.status,
            StatusCode::NO_CONTENT
        );
        drop(tx);
    };
    let (reply, ()) = tokio::join!(upload, feed);
    assert_eq!(reply.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(app.get("/dav/f").await.body, b"v2");
    assert_eq!(app.versions_in("staged").await, 0);

    // COPY: a stale tag is refused, the current one copies.
    let copy = |value: String| {
        app.req("COPY", "/dav/f")
            .header("if-match", value)
            .header("destination", format!("{ORIGIN}/dav/c"))
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        app.send(copy(etag.clone())).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    let current = app.get("/dav/f").await.etag();
    assert_eq!(
        app.send(copy(current.clone())).await.status,
        StatusCode::CREATED
    );
    assert_eq!(app.get("/dav/c").await.body, b"v2");
    // Both forms on one request, seeing the same file, hold together.
    let both = app
        .send(
            app.req("MOVE", "/dav/f")
                .header("if-match", &current)
                .header("if", format!("([{current}])"))
                .header("destination", format!("{ORIGIN}/dav/g"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(both.status, StatusCode::CREATED);
    assert_eq!(app.get("/dav/g").await.body, b"v2");
}

// ---------------------------------------------------------------- DAV-2

#[tokio::test]
async fn dav2_unreadable_content_is_refused_before_headers() {
    let app = App::new().await;
    let bytes = data(2 * STRIPE as u64, 30);
    app.put("/dav/f", &bytes).await;
    // One corrupt account of five: the read goes around it.
    app.faults[0].set_corrupt_reads(true);
    assert_eq!(app.get("/dav/f").await.body, bytes);
    // Three of five: fewer than k verified shards. No body, no zeros.
    app.faults[1].set_corrupt_reads(true);
    app.faults[2].set_corrupt_reads(true);
    let reply = app.get("/dav/f").await;
    assert_unavailable(&reply, "corrupt shards");
    // A plain-text status, not a body of the file's length.
    assert!(reply.header("etag").is_none());
    assert_eq!(
        reply.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert!(reply.body.len() < 100);
    // HEAD reads nothing and still answers.
    assert_eq!(app.simple("HEAD", "/dav/f").await.status, StatusCode::OK);
}

#[tokio::test]
async fn dav2_a_failure_after_the_headers_cuts_the_body_short() {
    let app = App::new().await;
    let bytes = data(16 * STRIPE as u64, 31);
    app.put("/dav/big", &bytes).await;
    let response = app
        .raw(app.req("GET", "/dav/big").body(Body::empty()).unwrap())
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-length"],
        bytes.len().to_string().as_str()
    );
    let mut stream = response.into_body().into_data_stream();
    let mut received = Vec::new();
    while received.len() < 64 * KIB {
        received.extend_from_slice(&stream.next().await.unwrap().unwrap());
    }
    // Every account goes away mid-download.
    app.all_faults(|f| f.set(Condition::Unavailable, None));
    let mut failed = false;
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => received.extend_from_slice(&chunk),
            Err(_) => {
                failed = true;
                break;
            }
        }
    }
    assert!(failed, "the body must end with an error");
    assert!(received.len() < bytes.len());
    // What arrived is a verified prefix, never filler.
    assert_eq!(received, &bytes[..received.len()]);
}

// ---------------------------------------------------------------- DAV-3

#[tokio::test]
async fn dav3_overwrite_moves_replace_atomically_or_not_at_all() {
    let app = App::new().await;
    app.put("/dav/new", b"new").await;
    app.put("/dav/old", b"old").await;
    // Overwrite: F onto an existing file.
    let refused = app
        .transfer("MOVE", "/dav/new", "/dav/old", Some("F"))
        .await;
    assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(app.get("/dav/old").await.body, b"old");
    assert_eq!(app.get("/dav/new").await.body, b"new");
    // Overwrite: T (the default) replaces it in one step.
    let replaced = app.transfer("MOVE", "/dav/new", "/dav/old", None).await;
    assert_eq!(replaced.status, StatusCode::NO_CONTENT);
    assert_eq!(app.get("/dav/old").await.body, b"new");
    assert_eq!(app.get("/dav/new").await.status, StatusCode::NOT_FOUND);

    // A file replaces a whole directory.
    app.mkcol("/dav/tree").await;
    app.put("/dav/tree/leaf", b"leaf").await;
    let over_dir = app
        .transfer("MOVE", "/dav/old", "/dav/tree", Some("T"))
        .await;
    assert_eq!(over_dir.status, StatusCode::NO_CONTENT);
    assert_eq!(app.get("/dav/tree").await.body, b"new");
    assert_eq!(
        app.get("/dav/tree/leaf").await.status,
        StatusCode::NOT_FOUND
    );

    // A replacement that cannot happen (the destination is locked by
    // another credential) leaves both sides as they were.
    app.put("/dav/a", b"a").await;
    app.put("/dav/b", b"b").await;
    let other = app.device(Capability::ReadWrite).await;
    assert_eq!(app.lock("/dav/b", &other, "0").await.status, StatusCode::OK);
    let blocked = app.transfer("MOVE", "/dav/a", "/dav/b", None).await;
    assert_eq!(blocked.status, StatusCode::LOCKED);
    assert_eq!(app.get("/dav/a").await.body, b"a");
    assert_eq!(app.get("/dav/b").await.body, b"b");

    // A COPY over an existing file whose upload fails keeps the old file.
    app.put("/dav/c", b"c").await;
    app.all_faults(|f| f.set(Condition::Unavailable, None));
    let failed = app.transfer("COPY", "/dav/a", "/dav/c", None).await;
    assert!(failed.status.is_server_error(), "{}", failed.status);
    app.all_faults(|f| f.clear(Condition::Unavailable));
    assert_eq!(app.get("/dav/c").await.body, b"c");
    assert_eq!(app.versions_in("staged").await, 0);
}

// ---------------------------------------------------------------- DAV-4

#[tokio::test]
async fn dav4_locks_bind_their_credential_and_survive_a_restart() {
    let app = App::new().await;
    let other = app.device(Capability::ReadWrite).await;
    app.mkcol("/dav/d").await;
    app.put("/dav/d/f", b"one").await;

    let locked = app.lock("/dav/d", &app.rw, "infinity").await;
    assert_eq!(locked.status, StatusCode::OK, "{}", locked.text());
    let token = lock_token(&locked);
    assert!(token.starts_with("urn:uuid:"));
    let text = locked.text();
    assert!(text.contains("<D:depth>infinity</D:depth>"));
    assert!(text.contains("mailto:me@example.test"));
    assert!(text.contains("Second-600"));
    // Only exclusive locks exist.
    app.put("/dav/solo", b"s").await;
    let shared = app
        .send(
            request("LOCK", "/dav/solo")
                .header(header::AUTHORIZATION, &other)
                .body(Body::from(LOCKINFO.replace("exclusive", "shared")))
                .unwrap(),
        )
        .await;
    assert_eq!(shared.status, StatusCode::PRECONDITION_FAILED);
    assert!(
        !app.propfind("/dav/solo", "0", "")
            .await
            .text()
            .contains("urn:uuid:")
    );
    // A second lock conflicts.
    let conflict = app.lock("/dav/d/f", &other, "0").await;
    assert_eq!(conflict.status, StatusCode::LOCKED);

    // Without the token, nobody writes; not even the holder.
    assert_eq!(app.put("/dav/d/f", b"two").await.status, StatusCode::LOCKED);
    let foreign = app
        .send(
            request("PUT", "/dav/d/f")
                .header(header::AUTHORIZATION, &other)
                .header("content-length", 3)
                .header("if", format!("(<{token}>)"))
                .body(Body::from("two"))
                .unwrap(),
        )
        .await;
    assert_eq!(
        foreign.status,
        StatusCode::LOCKED,
        "a token is not a credential"
    );
    let with_token = |method: &str, path: &str| {
        app.req(method, path)
            .header("if", format!("(<{token}>)"))
            .header("content-length", 3)
    };
    let written = app
        .send(
            with_token("PUT", "/dav/d/f")
                .body(Body::from("two"))
                .unwrap(),
        )
        .await;
    assert_eq!(written.status, StatusCode::NO_CONTENT);
    // An If header with an unknown token fails the request.
    let stale = app
        .send(
            app.req("PUT", "/dav/d/f")
                .header("if", "(<urn:uuid:00000000-0000-4000-8000-000000000000>)")
                .header("content-length", 3)
                .body(Body::from("bad"))
                .unwrap(),
        )
        .await;
    assert_eq!(stale.status, StatusCode::PRECONDITION_FAILED);
    // A browser session (the owner) honors the device's lock too.
    let session = app
        .auth
        .login(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    let cookie = format!("{SESSION_COOKIE}={}", *session.token.to_text());
    let browser = app
        .send(
            request("DELETE", "/dav/d/f")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, ORIGIN)
                .header(CSRF_HEADER, session.token.csrf_token())
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(browser.status, StatusCode::LOCKED);
    // PROPFIND shows the lock, also on members of a depth-infinity lock;
    // a depth-0 lock shows only on its own resource.
    let shown = app.propfind("/dav/d/f", "0", "").await;
    assert!(shown.text().contains(&token), "{}", shown.text());
    app.mkcol("/dav/z").await;
    app.mkcol("/dav/z/child").await;
    let shallow = app.lock("/dav/z", &other, "0").await;
    let shallow_token = lock_token(&shallow);
    let parent = app.propfind("/dav/z", "0", "").await.text();
    assert!(parent.contains(&shallow_token), "{parent}");
    assert!(parent.contains("<D:depth>0</D:depth>"), "{parent}");
    let child = app.propfind("/dav/z/child", "0", "").await.text();
    assert!(!child.contains(&shallow_token), "{child}");
    // A depth-0 lock on a collection does not stop changes to members.
    assert_eq!(
        app.put("/dav/z/child/x", b"x").await.status,
        StatusCode::CREATED
    );

    // The lock outlives a restart.
    let app = app.restart().await;
    assert_eq!(app.put("/dav/d/f", b"xxx").await.status, StatusCode::LOCKED);
    let refreshed = app
        .send(
            app.req("LOCK", "/dav/d")
                .header("if", format!("(<{token}>)"))
                .header("timeout", "Second-60")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(refreshed.status, StatusCode::OK, "{}", refreshed.text());
    assert!(refreshed.text().contains("Second-60"));
    // Only the holder unlocks.
    let unlock = |credentials: &str| {
        request("UNLOCK", "/dav/d")
            .header(header::AUTHORIZATION, credentials)
            .header("lock-token", format!("<{token}>"))
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(app.send(unlock(&other)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(
        app.send(unlock(&app.rw)).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(app.send(unlock(&app.rw)).await.status, StatusCode::CONFLICT);
    assert_eq!(
        app.put("/dav/d/f", b"xxx").await.status,
        StatusCode::NO_CONTENT
    );

    // LOCK on an unmapped URL creates an empty file to hold the lock.
    let fresh = app.lock("/dav/d/new", &app.rw, "0").await;
    assert_eq!(fresh.status, StatusCode::CREATED, "{}", fresh.text());
    let fresh_token = lock_token(&fresh);
    assert_eq!(app.get("/dav/d/new").await.body, b"");
    let filled = app
        .send(
            app.req("PUT", "/dav/d/new")
                .header("if", format!("(<{fresh_token}>)"))
                .header("content-length", 4)
                .body(Body::from("full"))
                .unwrap(),
        )
        .await;
    assert_eq!(filled.status, StatusCode::NO_CONTENT);

    // A lock expires on the clock.
    let short = app
        .send(
            app.req("LOCK", "/dav/d/f")
                .header("timeout", "Second-5")
                .body(Body::from(LOCKINFO))
                .unwrap(),
        )
        .await;
    assert_eq!(short.status, StatusCode::OK);
    app.clock.advance(Duration::from_secs(6));
    let reply = app
        .send(
            request("PUT", "/dav/d/f")
                .header(header::AUTHORIZATION, &other)
                .header("content-length", 3)
                .body(Body::from("yyy"))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn dav4_etag_conditions_guard_delete_and_move() {
    let app = App::new().await;
    let etag = app.put("/dav/f", b"one").await.etag();
    let conditional = |method: &str, value: &str| {
        app.req(method, "/dav/f")
            .header("if-match", value)
            .header("destination", format!("{ORIGIN}/dav/g"))
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        app.send(conditional("DELETE", "\"9.9\"")).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        app.send(conditional("MOVE", "\"9.9\"")).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    // The If header's ETag form, tagged and untagged.
    let tagged = app
        .send(
            app.req("DELETE", "/dav/f")
                .header("if", format!("<{ORIGIN}/dav/f> ([\"9.9\"])"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(tagged.status, StatusCode::PRECONDITION_FAILED);
    // `<DAV:no-lock>` never matches, so `Not` of it always holds.
    let if_header = |value: &'static str| {
        app.req("PROPFIND", "/dav/f")
            .header("depth", "0")
            .header("if", value)
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        app.send(if_header("(<DAV:no-lock>)")).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        app.send(if_header("(Not <DAV:no-lock>)")).await.status,
        StatusCode::MULTI_STATUS
    );
    assert_eq!(
        app.send(conditional("MOVE", &etag)).await.status,
        StatusCode::CREATED
    );
    let etag = app.get("/dav/g").await.etag();
    let untagged = app
        .send(
            app.req("DELETE", "/dav/g")
                .header("if", format!("([{etag}])"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(untagged.status, StatusCode::NO_CONTENT);
}

// ---------------------------------------------------------------- DAV-5

#[tokio::test]
async fn dav5_unavailable_accounts_are_503_with_retry_after() {
    let app = App::new().await;
    let bytes = data(STRIPE as u64, 40);
    app.put("/dav/f", &bytes).await;
    app.all_faults(|f| f.set(Condition::Unavailable, None));
    assert_unavailable(&app.get("/dav/f").await, "GET");
    assert_unavailable(&app.put("/dav/g", b"g").await, "PUT");
    // Metadata-only operations still work.
    assert_eq!(app.mkcol("/dav/d").await.status, StatusCode::CREATED);
    let listed = app.propfind("/dav/", "1", "").await;
    assert_eq!(listed.status, StatusCode::MULTI_STATUS);
    app.all_faults(|f| f.clear(Condition::Unavailable));
    assert_eq!(app.get("/dav/f").await.body, bytes);
    assert_eq!(app.get("/dav/g").await.status, StatusCode::NOT_FOUND);
    // Rate limiting is temporary too.
    app.all_faults(|f| {
        f.set(
            Condition::RateLimited {
                retry_after: Duration::from_secs(5),
            },
            None,
        );
    });
    assert_unavailable(&app.get("/dav/f").await, "rate limited");
}

// ---------------------------------------------------------------- credentials

#[tokio::test]
async fn read_only_devices_read_and_revoked_devices_stop() {
    let app = App::new().await;
    app.put("/dav/f", b"data").await;
    let ro = app.device(Capability::ReadOnly).await;
    let as_ro = |method: &str| {
        request(method, "/dav/f")
            .header(header::AUTHORIZATION, &ro)
            .header("content-length", 1)
            .body(Body::from("x"))
            .unwrap()
    };
    assert_eq!(app.send(as_ro("GET")).await.body, b"data");
    for method in [
        "PUT",
        "DELETE",
        "MKCOL",
        "LOCK",
        "PROPPATCH",
        "MOVE",
        "COPY",
    ] {
        assert_eq!(
            app.send(as_ro(method)).await.status,
            StatusCode::FORBIDDEN,
            "{method}"
        );
    }
    app.auth.revoke_all_devices().await.unwrap();
    let reply = app.get("/dav/f").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn without_a_data_key_dav_answers_501() {
    let t = TestPool::new().await;
    let clock = Arc::new(FakeClock::new(START_MS));
    let wall = Arc::clone(&clock) as Arc<dyn WallClock>;
    let auth = Auth::new(&t.store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
    auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    let device = auth
        .create_device("laptop", Capability::ReadWrite, None)
        .await
        .unwrap();
    let limiter = LoginLimiter::new(LoginLimits::default(), clock as Arc<dyn Clock>);
    let app = router(
        auth,
        wall,
        limiter,
        cloude_pool::http::AccountAdmin::new(&t.store, cloude_pool::plugins::PluginSet::builtin()),
        None,
        None,
    );
    let reply = app
        .oneshot(
            request("GET", "/dav/")
                .header(header::AUTHORIZATION, basic(&device.password.to_text()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::NOT_IMPLEMENTED);
}

// ---------------------------------------------------------------- bounds

#[tokio::test]
async fn concurrent_downloads_are_bounded() {
    let app = App::with(DavOptions {
        max_concurrent_reads: 1,
        ..DavOptions::default()
    })
    .await;
    let bytes = data(4 * STRIPE as u64, 50);
    app.put("/dav/f", &bytes).await;
    let held = app
        .raw(app.req("GET", "/dav/f").body(Body::empty()).unwrap())
        .await;
    assert_eq!(held.status(), StatusCode::OK);
    // While one body is open, a second GET waits for it.
    let second = tokio::time::timeout(Duration::from_millis(300), app.get("/dav/f")).await;
    assert!(second.is_err(), "the second download must wait");
    // HEAD and PROPFIND do not read content and do not wait.
    assert_eq!(app.simple("HEAD", "/dav/f").await.status, StatusCode::OK);
    drop(held);
    let second = tokio::time::timeout(Duration::from_secs(30), app.get("/dav/f"))
        .await
        .unwrap();
    assert_eq!(second.body, bytes);
}

#[tokio::test]
async fn concurrent_uploads_and_copies_are_bounded() {
    let app = App::with(DavOptions {
        max_concurrent_writes: 1,
        write_permit_wait: Duration::from_millis(300),
        ..DavOptions::default()
    })
    .await;
    app.put("/dav/src", b"source").await;
    // Uploads wait for a fake clock that does not move yet.
    app.all_faults(|f| f.set_latency(Duration::from_secs(10)));
    let held = tokio::spawn({
        let router = app.router.clone();
        let request = app
            .req("PUT", "/dav/held")
            .header(header::CONTENT_LENGTH, 4)
            .body(Body::from("held"))
            .unwrap();
        async move { router.oneshot(request).await.unwrap().status() }
    });
    while app.versions_in("staged").await == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Without the bound these would wait for the held upload: fail, not hang.
    let refused = tokio::time::timeout(Duration::from_secs(10), app.put("/dav/other", b"x"))
        .await
        .expect("a refusal, not a wait");
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.header("retry-after"), Some("5"));
    assert_eq!(refused.text(), "too many uploads and copies at once");
    let copy = app.send(
        app.req("COPY", "/dav/src")
            .header("destination", "/dav/copy")
            .body(Body::empty())
            .unwrap(),
    );
    let copy = tokio::time::timeout(Duration::from_secs(10), copy)
        .await
        .expect("a refusal, not a wait");
    assert_eq!(copy.status, StatusCode::SERVICE_UNAVAILABLE);
    // MOVE and MKCOL transfer nothing and take no slot.
    assert_eq!(
        app.simple("MKCOL", "/dav/d").await.status,
        StatusCode::CREATED
    );

    app.all_faults(|f| f.set_latency(Duration::ZERO));
    app.clock.advance(Duration::from_secs(10));
    assert_eq!(held.await.unwrap(), StatusCode::CREATED);
    assert_eq!(
        app.put("/dav/other", b"x").await.status,
        StatusCode::CREATED
    );
    assert_eq!(app.get("/dav/held").await.body, b"held");
}

// ---------------------------------------------------------------- on the wire

/// The router behind the real HTTPS listener on loopback, with a hyper
/// HTTP/1.1 client: what a mount client sees when a body fails.
mod wire {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::Bytes;
    use axum::http::Request;
    use cloude_pool::clock::{SystemWallClock, WallClock};
    use cloude_pool::http::server::{Limits, serve};
    use cloude_pool::http::tls::{LoadedTls, TlsSource, load};
    use http_body_util::BodyExt;
    use hyper::body::Incoming;
    use hyper::client::conn::http1::SendRequest;
    use hyper_util::rt::TokioIo;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsConnector;

    pub struct Wire {
        pub addr: SocketAddr,
        roots: rustls::RootCertStore,
        _stop: tokio::sync::oneshot::Sender<()>,
    }

    impl Wire {
        pub async fn start(app: &super::App) -> Self {
            Self::start_with(app, Limits::default()).await
        }

        pub async fn start_with(app: &super::App, limits: Limits) -> Self {
            let now = SystemWallClock.unix_ms().unwrap();
            let source = TlsSource::Generated {
                names: vec!["localhost".to_owned()],
            };
            let LoadedTls { config, .. } = load(&source, app.t.dir.path(), now).unwrap();
            let mut roots = rustls::RootCertStore::empty();
            let pem = app.t.dir.path().join("tls").join("self-signed.crt.pem");
            for cert in CertificateDer::pem_file_iter(&pem).unwrap() {
                roots.add(cert.unwrap()).unwrap();
            }
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(serve(listener, config, app.router.clone(), limits, async {
                let _ = stopped.await;
            }));
            Self {
                addr,
                roots,
                _stop: stop,
            }
        }

        pub fn host(&self) -> String {
            format!("localhost:{}", self.addr.port())
        }

        /// One connection; the caller sends requests and the connection
        /// task ends with its result.
        pub async fn connect<B>(
            &self,
        ) -> (
            SendRequest<B>,
            tokio::task::JoinHandle<Result<(), hyper::Error>>,
        )
        where
            B: hyper::body::Body + Send + 'static,
            B::Data: Send,
            B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        {
            self.connect_on(TcpStream::connect(self.addr).await.unwrap())
                .await
        }

        /// [`Wire::connect`] with a small receive window, so that a client
        /// that stops reading soon stalls the server's writes.
        pub async fn connect_small_window<B>(
            &self,
        ) -> (
            SendRequest<B>,
            tokio::task::JoinHandle<Result<(), hyper::Error>>,
        )
        where
            B: hyper::body::Body + Send + 'static,
            B::Data: Send,
            B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(8 * 1024).unwrap();
            self.connect_on(socket.connect(self.addr).await.unwrap())
                .await
        }

        async fn connect_on<B>(
            &self,
            tcp: TcpStream,
        ) -> (
            SendRequest<B>,
            tokio::task::JoinHandle<Result<(), hyper::Error>>,
        )
        where
            B: hyper::body::Body + Send + 'static,
            B::Data: Send,
            B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        {
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let mut config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(self.roots.clone())
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            let tls = TlsConnector::from(Arc::new(config))
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .unwrap();
            let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
                .await
                .unwrap();
            (sender, tokio::spawn(connection))
        }
    }

    pub async fn body_text(response: hyper::Response<Incoming>) -> (u16, Vec<u8>) {
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, body.to_vec())
    }

    pub fn get(wire: &Wire, auth: &str, path: &str) -> Request<http_body_util::Empty<Bytes>> {
        Request::get(path)
            .header("host", wire.host())
            .header("authorization", auth)
            .body(http_body_util::Empty::new())
            .unwrap()
    }
}

#[tokio::test]
async fn on_the_wire_a_failed_download_is_cut_short_and_a_dropped_upload_changes_nothing() {
    use http_body_util::BodyExt;

    let app = App::new().await;
    let bytes = data(16 * STRIPE as u64, 70);
    app.put("/dav/big", &bytes).await;
    let wire = wire::Wire::start(&app).await;

    // A whole download over TLS.
    let (mut sender, _conn) = wire.connect().await;
    let response = sender
        .send_request(wire::get(&wire, &app.rw, "/dav/big"))
        .await
        .unwrap();
    let (status, body) = wire::body_text(response).await;
    assert_eq!(status, 200);
    assert_eq!(body, bytes);

    // Accounts fail after the headers: the client gets a verified prefix
    // and then a broken body, short of Content-Length.
    let (mut sender, conn) = wire.connect().await;
    let response = sender
        .send_request(wire::get(&wire, &app.rw, "/dav/big"))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-length"],
        bytes.len().to_string().as_str()
    );
    let mut body = response.into_body();
    let mut received = Vec::new();
    while received.len() < 64 * KIB {
        let frame = body.frame().await.unwrap().unwrap();
        received.extend_from_slice(frame.data_ref().unwrap());
    }
    app.all_faults(|f| f.set(Condition::Unavailable, None));
    let mut broken = false;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => received.extend_from_slice(frame.data_ref().unwrap()),
            Err(_) => {
                // Observed: rustls reports the peer closing without
                // close_notify, so the truncation is detectable.
                broken = true;
                break;
            }
        }
    }
    assert!(broken, "the client must see the body break");
    assert!(received.len() < bytes.len());
    assert_eq!(received, &bytes[..received.len()]);
    let _ = conn.await;
    app.all_faults(|f| f.clear(Condition::Unavailable));

    // An upload whose client goes away mid-body.
    let old = app.get("/dav/big").await.etag();
    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<hyper::body::Frame<Bytes>, std::io::Error>>(1);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let (mut sender, conn) = wire.connect().await;
    let request = Request::put("/dav/big")
        .header("host", wire.host())
        .header("authorization", &app.rw)
        .header("content-length", 4 * STRIPE)
        .body(http_body_util::StreamBody::new(stream))
        .unwrap();
    let pending = tokio::spawn(async move { sender.send_request(request).await });
    for i in 0..2 {
        tx.send(Ok(hyper::body::Frame::data(Bytes::from(data(
            STRIPE as u64,
            80 + i,
        )))))
        .await
        .unwrap();
    }
    // The client dies: its connection is dropped.
    pending.abort();
    conn.abort();
    drop(tx);
    // The server notices the broken body; give it a moment to finish.
    for _ in 0..100 {
        if app.versions_in("staged").await == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let after = app.get("/dav/big").await;
    assert_eq!(after.etag(), old);
    assert_eq!(after.body, bytes);
    assert_eq!(app.versions_in("committed").await, 1);
    // The broken body reached the write, which abandoned its version while
    // the server runs; recovery at the next open finds nothing left.
    assert_eq!(app.versions_in("staged").await, 0);
    let app = app.restart().await;
    assert_eq!(app.versions_in("staged").await, 0);
    assert_eq!(app.get("/dav/big").await.body, bytes);
}

// ---------------------------------------------------------------- stalls (M3-5)

/// Limits short enough for a test, long enough for loopback.
const STALL: Duration = Duration::from_millis(400);

fn stall_limits() -> cloude_pool::http::server::Limits {
    cloude_pool::http::server::Limits {
        write_stall: STALL,
        header_timeout: Duration::from_secs(1),
        ..cloude_pool::http::server::Limits::default()
    }
}

fn stall_options() -> DavOptions {
    DavOptions {
        max_concurrent_reads: 1,
        read_permit_wait: STALL,
        body_idle: STALL,
        ..DavOptions::default()
    }
}

/// A client that stops sending its upload gets 408 and loses the
/// connection; the upload's staged version is abandoned at once and the
/// file keeps its old version.
#[tokio::test]
async fn on_the_wire_an_upload_that_stops_sending_times_out() {
    let app = App::with(stall_options()).await;
    app.put("/dav/f", b"old").await;
    let wire = wire::Wire::start_with(&app, stall_limits()).await;

    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<hyper::body::Frame<Bytes>, std::io::Error>>(1);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let (mut sender, conn) = wire.connect().await;
    let request = Request::put("/dav/f")
        .header("host", wire.host())
        .header("authorization", &app.rw)
        .header("content-length", 4 * STRIPE)
        .body(http_body_util::StreamBody::new(stream))
        .unwrap();
    let pending = tokio::spawn(async move { sender.send_request(request).await });
    tx.send(Ok(hyper::body::Frame::data(Bytes::from(data(
        STRIPE as u64,
        90,
    )))))
    .await
    .unwrap();
    // The client keeps its connection open but sends nothing more.
    let response = tokio::time::timeout(Duration::from_secs(20), pending)
        .await
        .expect("the server answers a stalled upload")
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 408);
    assert_eq!(response.headers()["connection"], "close");
    let ended = tokio::time::timeout(Duration::from_secs(20), conn).await;
    assert!(ended.is_ok(), "the server closes the connection");
    drop(tx);
    assert_eq!(app.versions_in("staged").await, 0);
    assert_eq!(app.get("/dav/f").await.body, b"old");

    // A slow but steady upload, pausing for less than the limit, is fine.
    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<hyper::body::Frame<Bytes>, std::io::Error>>(1);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let (mut sender, _conn) = wire.connect().await;
    let request = Request::put("/dav/f")
        .header("host", wire.host())
        .header("authorization", &app.rw)
        .header("content-length", 4 * STRIPE)
        .body(http_body_util::StreamBody::new(stream))
        .unwrap();
    let pending = tokio::spawn(async move { sender.send_request(request).await });
    let bytes = data(4 * STRIPE as u64, 91);
    for chunk in bytes.chunks(STRIPE) {
        tokio::time::sleep(STALL / 2).await;
        tx.send(Ok(hyper::body::Frame::data(Bytes::copy_from_slice(chunk))))
            .await
            .unwrap();
    }
    drop(tx);
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(app.get("/dav/f").await.body, bytes);
}

/// A client that stops reading a download loses its connection after the
/// write stall limit, and its read slot is free again.
#[tokio::test]
async fn on_the_wire_a_download_nobody_reads_frees_its_slot() {
    let app = App::with(stall_options()).await;
    let bytes = data(32 * STRIPE as u64, 92);
    app.put("/dav/big", &bytes).await;
    let wire = wire::Wire::start_with(&app, stall_limits()).await;

    let (mut sender, conn) = wire.connect_small_window().await;
    let response = sender
        .send_request(wire::get(&wire, &app.rw, "/dav/big"))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // The only read slot is held: another download waits, then gets 503.
    let busy = app.get("/dav/big").await;
    assert_unavailable(&busy, "while the slot is held");
    // The client never reads the body; the server gives up on it. (The
    // client's connection task cannot notice: it does not read either.)
    let mut freed = None;
    for _ in 0..50 {
        let reply = app.get("/dav/big").await;
        if reply.status == StatusCode::OK {
            freed = Some(reply);
            break;
        }
    }
    assert_eq!(freed.expect("the slot is free again").body, bytes);
    // What the client gets when it reads at last: a body cut short.
    let read = tokio::time::timeout(Duration::from_secs(30), async {
        use http_body_util::BodyExt;
        response.into_body().collect().await
    })
    .await
    .expect("the body ends");
    assert!(read.is_err(), "the stalled body was cut off");
    let _ = conn.await;
}

/// Neither limit cuts off a request whose handler works for longer than
/// both (stall.rs: hyper leaves a read pending meanwhile, which is not
/// timed).
#[tokio::test]
async fn on_the_wire_a_long_copy_is_not_cut_off() {
    let app = App::with(stall_options()).await;
    let bytes = data(2 * STRIPE as u64, 93);
    app.put("/dav/src", &bytes).await;
    let wire = wire::Wire::start_with(&app, stall_limits()).await;

    // Every backend request now waits for the fake clock.
    app.all_faults(|f| f.set_latency(Duration::from_secs(1)));
    let (mut sender, _conn) = wire.connect().await;
    let request = Request::builder()
        .method("COPY")
        .uri("/dav/src")
        .header("host", wire.host())
        .header("authorization", &app.rw)
        .header("destination", format!("https://{}/dav/dst", wire.host()))
        .body(http_body_util::Empty::<Bytes>::new())
        .unwrap();
    let pending = tokio::spawn(async move { sender.send_request(request).await });
    tokio::time::sleep(STALL * 4).await;
    assert!(!pending.is_finished(), "the copy is still working");
    app.all_faults(|f| f.set_latency(Duration::ZERO));
    app.clock.advance(Duration::from_secs(1));
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), 201);
    assert_eq!(app.get("/dav/dst").await.body, bytes);
}

/// hyper's header timeout also closes a kept-alive connection on which no
/// next request arrives (hyper 1.13.1 starts it when it begins reading a
/// request head).
#[tokio::test]
async fn on_the_wire_an_idle_kept_alive_connection_is_closed() {
    let app = App::new().await;
    app.put("/dav/f", b"x").await;
    let wire = wire::Wire::start_with(&app, stall_limits()).await;
    let (mut sender, conn) = wire.connect().await;
    let response = sender
        .send_request(wire::get(&wire, &app.rw, "/dav/f"))
        .await
        .unwrap();
    assert_eq!(wire::body_text(response).await, (200, b"x".to_vec()));
    let ended = tokio::time::timeout(Duration::from_secs(10), conn).await;
    assert!(ended.is_ok(), "the idle connection is closed by the server");
}

// ------------------------------------------------- limits on element names

/// A PROPFIND, PROPPATCH, or LOCK body that binds `ns` and uses it for
/// `count` elements.
fn named(method: &str, ns: &str, count: usize) -> String {
    let names: String = (0..count).map(|i| format!("<Z:p{i}/>")).collect();
    match method {
        "PROPFIND" => format!(
            r#"<D:propfind xmlns:D="DAV:" xmlns:Z="{ns}"><D:prop>{names}</D:prop></D:propfind>"#
        ),
        "PROPPATCH" => format!(
            r#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="{ns}"><D:set><D:prop>{names}</D:prop></D:set></D:propertyupdate>"#
        ),
        _ => LOCKINFO.replace(
            "</D:lockinfo>",
            &format!(r#"<Z:x xmlns:Z="{ns}">{names}</Z:x></D:lockinfo>"#),
        ),
    }
}

/// A short body must not buy a reply or a tree many times its size by
/// repeating one long namespace.
#[tokio::test]
async fn a_long_namespace_repeated_by_many_elements_is_refused() {
    let app = App::new().await;
    app.put("/dav/f", b"x").await;
    let ns = "n".repeat(4000);
    for method in ["PROPFIND", "PROPPATCH", "LOCK"] {
        let send = |ns: &str, count| {
            app.send(
                app.req(method, "/dav/f")
                    .header("depth", "0")
                    .body(Body::from(named(method, ns, count)))
                    .unwrap(),
            )
        };
        assert_eq!(send(&ns, 600).await.status, 413, "{method}");
        let reply = send("urn:z", 100).await;
        assert!(reply.status.is_success(), "{method}: {}", reply.text());
    }
}

/// Names that take much room in the reply make the pages of a listing
/// shorter; the listing stays complete.
#[tokio::test]
async fn a_listing_with_many_unknown_properties_is_complete() {
    let app = App::new().await;
    for i in 0..60 {
        app.t.ns.create_dir(&p(&format!("/d{i:02}"))).await.unwrap();
    }
    // `>` takes four bytes in the reply, so 60 entries exceed one page.
    let body = named("PROPFIND", &">".repeat(70), 200);
    let response = app
        .raw(
            app.req("PROPFIND", "/dav/")
                .header("depth", "1")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), 207);
    let mut stream = response.into_body().into_data_stream();
    let (mut text, mut largest) = (Vec::new(), 0);
    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
        let chunk = chunk.unwrap();
        largest = largest.max(chunk.len());
        text.extend_from_slice(&chunk);
    }
    assert!(text.len() > 3 << 20, "{}", text.len());
    assert!(largest < 2 << 20, "a chunk of {largest} bytes");
    let text = String::from_utf8(text).unwrap();
    for i in 0..60 {
        let href = format!("<D:href>/dav/d{i:02}/</D:href>");
        assert_eq!(text.matches(&href).count(), 1, "{href}");
    }
}

#[tokio::test]
async fn element_names_xml_does_not_allow_are_refused() {
    let app = App::new().await;
    app.put("/dav/f", b"x").await;
    let lock = LOCKINFO.replace(
        "</D:lockinfo>",
        "<D:owner><a&b>me</a&b></D:owner></D:lockinfo>",
    );
    let find = r#"<propfind xmlns="DAV:"><prop><a&b/></prop></propfind>"#.to_owned();
    for (method, body) in [("LOCK", lock), ("PROPFIND", find)] {
        let reply = app
            .send(
                app.req(method, "/dav/f")
                    .header("depth", "0")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await;
        assert_eq!(reply.status, 400, "{method}");
    }
    assert_eq!(
        app.put("/dav/f", b"y").await.status,
        204,
        "no lock was made"
    );
}

/// What a dropped upload may leave: (abandoned versions, staged versions,
/// live shard rows of abandoned versions, reservations, staging files).
async fn leftovers(app: &App) -> (i64, i64, i64, i64, usize) {
    let raw = raw_pool(&metadata_path(app.t.dir.path())).await;
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM shard_objects s JOIN file_versions v ON v.id = s.version_id \
         WHERE v.state = 'abandoned' AND s.state IN ('planned', 'stored')",
    )
    .fetch_one(&raw)
    .await
    .unwrap();
    let reserved: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM capacity_reservations")
        .fetch_one(&raw)
        .await
        .unwrap();
    raw.close().await;
    let staging = std::fs::read_dir(app.t.dir.path().join("staging"))
        .unwrap()
        .count();
    (
        app.versions_in("abandoned").await,
        app.versions_in("staged").await,
        live,
        reserved,
        staging,
    )
}

/// Staging files that hold a whole shard of a full stripe.
fn full_shards(staging: &std::path::Path) -> usize {
    std::fs::read_dir(staging)
        .unwrap()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .filter(|file| file.len() > STRIPE as u64)
        .count()
}

/// A client that goes away while the server still uploads its file or its
/// copy: what it staged is abandoned while the server runs, not at the next
/// start. A copy's handler is dropped at once. While the server stores one
/// stripe of an upload it does not read the connection, so it sees that the
/// client is gone only when those transfers are over.
#[tokio::test]
async fn on_the_wire_a_client_gone_during_an_upload_or_copy_leaves_nothing_behind() {
    let app = App::with(stall_options()).await;
    let bytes = data(2 * STRIPE as u64, 93);
    app.put("/dav/src", &bytes).await;
    let wire = wire::Wire::start_with(&app, stall_limits()).await;
    let staging = app.t.dir.path().join("staging");
    for (round, method, stripe_received) in
        [(1, "COPY", false), (2, "PUT", false), (3, "PUT", true)]
    {
        // Transfers wait for a fake clock that does not move yet.
        app.all_faults(|f| f.set_latency(Duration::from_secs(10)));
        let (mut sender, conn) = wire.connect().await;
        let mut request = Request::builder()
            .method(method)
            .header("host", wire.host())
            .header("authorization", &app.rw);
        let body = if method == "PUT" {
            request = request.uri("/dav/new");
            Bytes::from(bytes.clone())
        } else {
            request = request
                .uri("/dav/src")
                .header("destination", format!("https://{}/dav/dst", wire.host()));
            Bytes::new()
        };
        let request = request.body(http_body_util::Full::new(body)).unwrap();
        let pending = tokio::spawn(async move { sender.send_request(request).await });
        while app.versions_in("staged").await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        while stripe_received && full_shards(&staging) < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pending.abort();
        conn.abort();
        let _ = pending.await;
        let _ = conn.await;
        app.all_faults(|f| f.set_latency(Duration::ZERO));

        // The cleanup marks the version abandoned first, then deletes.
        let mut last = None;
        let done = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let state = leftovers(&app).await;
                if state == (round, 0, 0, 0, 0) {
                    break;
                }
                last = Some(state);
                if method == "PUT" {
                    // Transfers that began to wait before can end.
                    app.clock.advance(Duration::from_secs(10));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(
            done.await.is_ok(),
            "{method} {stripe_received}: (abandoned, staged, live rows, reservations, staging files) \
             stayed at {last:?}"
        );
    }
    assert_eq!(app.get("/dav/src").await.body, bytes);
    for path in ["/dav/dst", "/dav/new"] {
        assert_eq!(app.simple("GET", path).await.status, StatusCode::NOT_FOUND);
    }
}

/// A device revoked while it downloads: the download ends at its next
/// check, short of its length, instead of running to the end.
#[tokio::test]
async fn a_download_ends_once_its_device_is_revoked() {
    let app = App::with(DavOptions {
        revocation_check: Duration::from_millis(50),
        ..DavOptions::default()
    })
    .await;
    let bytes = data(8 * STRIPE as u64, 51);
    app.put("/dav/f", &bytes).await;
    let laptop = app
        .auth
        .create_device("laptop", Capability::ReadOnly, None)
        .await
        .unwrap();
    let get = |credentials: &str| {
        request("GET", "/dav/f")
            .header(header::AUTHORIZATION, credentials)
            .body(Body::empty())
            .unwrap()
    };
    let credentials = basic(&laptop.password.to_text());
    let response = app.raw(get(&credentials)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let first = body.next().await.unwrap().unwrap();
    app.auth.revoke_device(laptop.device.id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut received = first.len();
    let mut ended_with_error = false;
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(chunk) => received += chunk.len(),
            Err(_) => {
                ended_with_error = true;
                break;
            }
        }
    }
    assert!(ended_with_error, "the download ran to its end");
    assert!(received < bytes.len(), "{received} of {}", bytes.len());

    // A device that stays valid downloads everything with the same check.
    let ro = app.device(Capability::ReadOnly).await;
    let response = app.raw(get(&ro)).await;
    let mut body = response.into_body().into_data_stream();
    let mut all = Vec::new();
    while let Some(chunk) = body.next().await {
        all.extend_from_slice(&chunk.unwrap());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(all, bytes);
}

/// A weak tag in `If-None-Match` is compared weakly (RFC 9110), on every
/// line of the header.
#[tokio::test]
async fn if_none_match_compares_weakly_and_reads_every_line() {
    let app = App::new().await;
    let created = app.put("/dav/f", b"old").await;
    let etag = created.header("etag").unwrap().to_owned();
    let weak = format!("W/{etag}");
    let reply = app
        .send(
            app.req("GET", "/dav/f")
                .header("if-none-match", "\"1.1\"")
                .header("if-none-match", &weak)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::NOT_MODIFIED);
    let reply = app
        .send(
            app.req("PUT", "/dav/f")
                .header("if-none-match", &weak)
                .header(header::CONTENT_LENGTH, 3)
                .body(Body::from("new"))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(app.get("/dav/f").await.body, b"old");
}

/// A browser download through the owner's session: its idle limit does not
/// end a download in progress, but logging out does.
#[tokio::test]
async fn a_session_download_outlives_the_idle_limit_but_not_a_logout() {
    let app = App::with(DavOptions {
        revocation_check: Duration::from_millis(50),
        ..DavOptions::default()
    })
    .await;
    let bytes = data(8 * STRIPE as u64, 52);
    app.put("/dav/f", &bytes).await;
    let session = app
        .auth
        .login(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    let cookie = format!("{SESSION_COOKIE}={}", *session.token.to_text());
    let download = || async {
        let request = request("GET", "/dav/f")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let response = app.raw(request).await;
        assert_eq!(response.status(), StatusCode::OK);
        response.into_body().into_data_stream()
    };
    // Read everything left, slowly; `Err` if the stream ended with an error.
    async fn rest(mut body: axum::body::BodyDataStream, mut got: Vec<u8>) -> Result<Vec<u8>, ()> {
        while let Some(chunk) = body.next().await {
            got.extend_from_slice(&chunk.map_err(|_| ())?);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(got)
    }

    let mut body = download().await;
    let first = body.next().await.unwrap().unwrap().to_vec();
    // Past the seven-day idle limit, within the thirty-day maximum.
    app.clock.advance(Duration::from_secs(8 * 24 * 3600));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rest(body, first).await.unwrap(), bytes);

    let session = app
        .auth
        .login(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    let cookie = format!("{SESSION_COOKIE}={}", *session.token.to_text());
    let response = app
        .raw(
            request("GET", "/dav/f")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    let mut body = response.into_body().into_data_stream();
    let first = body.next().await.unwrap().unwrap().to_vec();
    app.auth.logout(&session.token).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        rest(body, first).await.is_err(),
        "the download ran to its end"
    );
}

// ------------------------------------------------------------ file browser

/// The owner's browser session: the cookie header and its CSRF token.
async fn browser(app: &App) -> (String, String) {
    let session = app
        .auth
        .login(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    let cookie = format!("{SESSION_COOKIE}={}", *session.token.to_text());
    (cookie, session.token.csrf_token())
}

async fn browse(app: &App, cookie: &str, path: &str) -> Reply {
    app.send(
        request("GET", path)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// A browser form POST from our own origin.
async fn submit(
    app: &App,
    (cookie, csrf): &(String, String),
    action: &str,
    fields: &[(&str, &str)],
) -> Reply {
    let mut fields = fields.to_vec();
    fields.push(("csrf", csrf));
    app.send(
        request("POST", &format!("/admin/files-do/{action}"))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(serde_urlencoded::to_string(&fields).unwrap()))
            .unwrap(),
    )
    .await
}

/// The hidden `node` and `version` fields of an entry's page.
fn pin_fields(page: &Reply) -> (String, String) {
    let text = page.text();
    let field = |name: &str| {
        let start = text.find(&format!("name=\"{name}\" value=\"")).unwrap() + name.len() + 15;
        text[start..start + text[start..].find('"').unwrap()].to_owned()
    };
    (field("node"), field("version"))
}

/// M4-1 gate: the browser and a mount see one tree, empty directories
/// included, whichever side changes it.
#[tokio::test]
async fn the_browser_and_a_mount_change_one_tree() {
    let app = App::new().await;
    let session = browser(&app).await;
    let made = submit(
        &app,
        &session,
        "mkdir",
        &[("parent", "/"), ("name", "docs")],
    )
    .await;
    assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.text());
    assert_eq!(made.header("location"), Some("/admin/files/"));
    let listing = app.propfind("/dav/", "1", "").await.text();
    assert!(listing.contains("<D:href>/dav/docs/</D:href>"), "{listing}");

    // An empty directory made by the mount shows in the browser.
    let mkcol = app
        .send(
            app.req("MKCOL", "/dav/docs/empty")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(mkcol.status, StatusCode::CREATED);
    let page = browse(&app, &session.0, "/admin/files/docs/").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.text()
            .contains(r#"<a href="/admin/files/docs/empty/">empty/</a>"#),
        "{}",
        page.text()
    );

    // Renamed in the browser, seen by the mount.
    let empty = browse(&app, &session.0, "/admin/files/docs/empty/").await;
    let (node, version) = pin_fields(&empty);
    assert_eq!(version, "");
    let fields = [
        ("path", "/docs/empty"),
        ("node", &node),
        ("version", ""),
        ("name", "leer"),
    ];
    let renamed = submit(&app, &session, "rename", &fields).await;
    assert_eq!(renamed.status, StatusCode::SEE_OTHER, "{}", renamed.text());
    assert_eq!(
        app.propfind("/dav/docs/empty", "0", "").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.propfind("/dav/docs/leer", "0", "").await.status,
        StatusCode::MULTI_STATUS
    );

    // A file put by the mount, moved by the browser, read by the mount.
    app.put("/dav/f.txt", b"hello").await;
    let page = browse(&app, &session.0, "/admin/files/f.txt").await;
    assert!(page.text().contains("5 bytes"), "{}", page.text());
    assert!(page.text().contains(r#"href="/dav/f.txt""#));
    let (node, version) = pin_fields(&page);
    let fields = [
        ("path", "/f.txt"),
        ("node", &node),
        ("version", &version),
        ("to", "/docs/leer"),
    ];
    let moved = submit(&app, &session, "move", &fields).await;
    assert_eq!(moved.status, StatusCode::SEE_OTHER, "{}", moved.text());
    assert_eq!(moved.header("location"), Some("/admin/files/docs/leer/"));
    assert_eq!(app.get("/dav/docs/leer/f.txt").await.body, b"hello");

    // Deleted in the browser with everything in it.
    let docs = browse(&app, &session.0, "/admin/files/docs/").await;
    let (node, _) = pin_fields(&docs);
    let fields = [("path", "/docs"), ("node", &node), ("version", "")];
    let deleted = submit(&app, &session, "delete", &fields).await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER, "{}", deleted.text());
    assert_eq!(
        app.get("/dav/docs/leer/f.txt").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browse(&app, &session.0, "/admin/files/docs/").await.status,
        StatusCode::NOT_FOUND
    );
}

/// A browser change names the entry as its page showed it, never replaces
/// an entry, and honors a mount client's lock.
#[tokio::test]
async fn browser_changes_are_pinned_never_replace_and_honor_locks() {
    let app = App::new().await;
    let session = browser(&app).await;
    app.put("/dav/f", b"one").await;
    let (node, version) = pin_fields(&browse(&app, &session.0, "/admin/files/f").await);

    // Replaced since the page was shown: refused, nothing changes.
    app.put("/dav/f", b"two").await;
    let stale = [("path", "/f"), ("node", &node), ("version", &version)];
    let reply = submit(&app, &session, "delete", &stale).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text());
    assert!(reply.text().contains("changed since this page was shown"));
    assert_eq!(app.get("/dav/f").await.body, b"two");

    // A rename onto an existing name replaces nothing.
    app.put("/dav/g", b"gee").await;
    let (node, version) = pin_fields(&browse(&app, &session.0, "/admin/files/f").await);
    let fields = [
        ("path", "/f"),
        ("node", &node),
        ("version", &version),
        ("name", "g"),
    ];
    let reply = submit(&app, &session, "rename", &fields).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text());
    assert_eq!(app.get("/dav/g").await.body, b"gee");

    // A device's lock refuses the owner's browser too.
    let lock = app
        .send(
            app.req("LOCK", "/dav/f")
                .header("timeout", "Second-60")
                .body(Body::from(LOCKINFO))
                .unwrap(),
        )
        .await;
    assert_eq!(lock.status, StatusCode::OK, "{}", lock.text());
    let fields = [
        ("path", "/f"),
        ("node", &node),
        ("version", &version),
        ("name", "h"),
    ];
    let reply = submit(&app, &session, "rename", &fields).await;
    assert_eq!(reply.status, StatusCode::LOCKED, "{}", reply.text());
    assert_eq!(app.get("/dav/f").await.body, b"two");

    // The root can be neither renamed nor deleted, and a forged path or
    // name is refused before the namespace sees it.
    let root_page = browse(&app, &session.0, "/admin/files/").await.text();
    assert!(!root_page.contains("files-do/delete"), "{root_page}");
    let reply = submit(
        &app,
        &session,
        "delete",
        &[("path", "/"), ("node", "1"), ("version", "")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text());
    for name in ["..", "a/b", "nul", "", "<b>", "a\"b"] {
        let reply = submit(&app, &session, "mkdir", &[("parent", "/"), ("name", name)]).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{name:?}: {}",
            reply.text()
        );
    }
    // Without a session's CSRF token, nothing happens.
    let reply = submit(
        &app,
        &(session.0.clone(), "forged".into()),
        "mkdir",
        &[("parent", "/"), ("name", "x")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        app.propfind("/dav/x", "0", "").await.status,
        StatusCode::NOT_FOUND
    );
}

/// Names with ampersands, apostrophes, percent signs, and Unicode are
/// escaped in pages, encoded in links, and reach the same entry through
/// both doors. (`<`, `>`, and `"` are not allowed in names at all; see
/// the previous test.)
#[tokio::test]
async fn names_round_trip_escaped_through_both_doors() {
    let app = App::new().await;
    let session = browser(&app).await;
    let name = "a & 'ü' 100% 日本";
    let made = submit(&app, &session, "mkdir", &[("parent", "/"), ("name", name)]).await;
    assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.text());
    let root = browse(&app, &session.0, "/admin/files/").await.text();
    assert!(root.contains("a &#38; &#39;ü&#39; 100% 日本/"), "{root}");
    let encoded = "a%20%26%20%27%C3%BC%27%20100%25%20%E6%97%A5%E6%9C%AC";
    let href = format!("/admin/files/{encoded}/");
    assert!(root.contains(&format!(r#"href="{href}""#)), "{root}");
    let page = browse(&app, &session.0, &href).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.text()
            .contains("<h1>a &#38; &#39;ü&#39; 100% 日本</h1>"),
        "{}",
        page.text()
    );
    // The rename field shows the name escaped inside its attribute.
    assert!(
        page.text()
            .contains(r#"value="a &#38; &#39;ü&#39; 100% 日本""#)
    );
    let dav = app.propfind(&format!("/dav/{encoded}"), "0", "").await;
    assert_eq!(dav.status, StatusCode::MULTI_STATUS);
    // A path the mount would refuse is refused here too.
    for bad in [
        "/admin/files/a%2Fb",
        "/admin/files/%FF",
        "/admin/files/%3Cb%3E",
    ] {
        assert_eq!(
            browse(&app, &session.0, bad).await.status,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
}

/// Listings are pages of at most 100 entries, linked by a cursor.
#[tokio::test]
async fn browser_listings_are_paginated() {
    let app = App::new().await;
    let session = browser(&app).await;
    app.send(app.req("MKCOL", "/dav/many").body(Body::empty()).unwrap())
        .await;
    for i in 0..230 {
        let path = format!("/dav/many/d{i:03}");
        let reply = app
            .send(app.req("MKCOL", &path).body(Body::empty()).unwrap())
            .await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    let mut seen = Vec::new();
    let mut url = "/admin/files/many/".to_owned();
    let mut pages = 0;
    loop {
        let page = browse(&app, &session.0, &url).await.text();
        pages += 1;
        let rows: Vec<String> = page
            .match_indices(r#"<a href="/admin/files/many/d"#)
            .map(|(at, _)| page[at + 22..at + 32].to_owned())
            .collect();
        assert!(rows.len() <= 100, "{}", rows.len());
        seen.extend(rows);
        let Some(at) = page.find(r#"<a href="/admin/files/many/?after="#) else {
            break;
        };
        let start = at + 9;
        url = page[start..start + page[start..].find('"').unwrap()].to_owned();
        assert!(page.contains("Next page"));
    }
    assert_eq!(pages, 3);
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 230);
}

/// M4-2: a file's page shows its version, placements, and protection; a
/// folder's page totals its direct children and each file's copies.
#[tokio::test]
async fn writes_follow_the_mirror_policy_of_their_path() {
    let app = App::new().await;
    let home = Registry::new(&app.t.store).hosts().await.unwrap()[0].id;
    let ns = &app.t.ns;
    app.put("/dav/a", b"abc").await;
    app.mkcol("/dav/x").await;
    ns.set_mirror_choice(
        &p("/x"),
        home,
        Some(MirrorChoice::Exclude),
        &Actor::system(),
    )
    .await
    .unwrap();

    // Nowhere to store: refused, and nothing is created.
    let put = app.put("/dav/x/f", b"abc").await;
    assert_eq!(put.status, StatusCode::INSUFFICIENT_STORAGE);
    for method in ["COPY", "MOVE"] {
        let reply = app.transfer(method, "/dav/a", "/dav/x/a", None).await;
        assert_eq!(reply.status, StatusCode::INSUFFICIENT_STORAGE, "{method}");
    }
    assert!(ns.stat(&p("/x/f")).await.is_err());
    assert!(ns.stat(&p("/x/a")).await.is_err());
    assert!(ns.stat(&p("/a")).await.is_ok());

    ns.set_mirror_choice(&p("/x"), home, None, &Actor::system())
        .await
        .unwrap();
    assert_eq!(
        app.put("/dav/x/f", b"abc").await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn browser_pages_show_placements_and_folder_totals() {
    let app = App::new().await;
    let session = browser(&app).await;
    app.put("/dav/a", b"abc").await;
    app.put("/dav/e", b"").await;
    app.send(app.req("MKCOL", "/dav/sub").body(Body::empty()).unwrap())
        .await;
    app.put("/dav/sub/x", &[1; 10]).await;
    app.send(app.req("MKCOL", "/dav/none").body(Body::empty()).unwrap())
        .await;

    let root = browse(&app, &session.0, "/admin/files/").await.text();
    assert!(
        root.contains("2 folders, 2 files (3 bytes; 1 empty)"),
        "{root}"
    );
    assert!(root.contains("Subfolders are not counted"));
    assert!(!root.contains("Namespace only"));
    assert!(
        root.contains("<td>1 of 1 target hosts complete</td>"),
        "{root}"
    );
    assert!(root.contains("<td>no content</td>"), "{root}");
    let none = browse(&app, &session.0, "/admin/files/none/").await.text();
    assert!(none.contains("0 folders, 0 files (0 bytes)"), "{none}");
    assert!(none.contains("Namespace only"));

    let file = browse(&app, &session.0, "/admin/files/a").await.text();
    for expected in [
        "Current version",
        "1 data + 2 parity shards per stripe",
        "<dt>Stripes</dt><dd>1</dd>",
        "Readable. The weakest stripe has 3 of 3 shard indexes",
        "it survives 2 more lost shards",
        "<td>home</td><td>yes</td><td>complete</td>",
        "<td class=\"num\">3 of 3</td>",
        "<td>localdisk</td><td>yes</td>",
        "<dt>Mirror backlog</dt><dd>none</dd>",
        "none yet since the upload",
    ] {
        assert!(file.contains(expected), "{expected}: {file}");
    }
    let empty = browse(&app, &session.0, "/admin/files/e").await.text();
    assert!(
        empty.contains("An empty file has no content and no shards."),
        "{empty}"
    );

    // A host added since has no copy: the column and the detail say so.
    common::target_host(&app.t.store, "later").await;
    let root = browse(&app, &session.0, "/admin/files/").await.text();
    assert!(
        root.contains(r#"<td class="warn">1 of 2 target hosts complete</td>"#),
        "{root}"
    );
    let file = browse(&app, &session.0, "/admin/files/a").await.text();
    assert!(
        file.contains("<td>later</td><td>yes</td><td class=\"warn\">no copy"),
        "{file}"
    );
}
