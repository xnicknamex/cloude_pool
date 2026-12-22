//! Real rclone mounts against the WebDAV handler (M3-4, ADR 0011 section 4).
//!
//! The server runs in this process over loopback TLS with a generated
//! certificate; content lives on local simulated accounts. rclone mounts
//! `/dav/` through FUSE and the tests use the mount with ordinary file
//! operations, then check what the server committed through its own
//! namespace. Nothing leaves the machine: the URL is `127.0.0.1`.
//!
//! These tests are ignored by default: they need Linux FUSE (`/dev/fuse`,
//! `fusermount3`) and an rclone binary named by `CLOUDE_POOL_RCLONE`. Run them
//! with `cargo test --test mount -- --ignored`; without the variable they
//! fail rather than pass silently. Verified with rclone v1.76.0. Set
//! `CLOUDE_POOL_MOUNT_DEBUG` to log rclone's requests (`-vv --dump headers`).
//!
//! The `windows_*` tests run the Windows rclone.exe with WinFsp from WSL2
//! against the same in-process server (see `mount/windows.rs`); they need
//! `CLOUDE_POOL_RCLONE_WINDOWS` instead and do not need FUSE.

#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use base64::Engine;
use cloude_pool::auth::{Auth, AuthPolicy, Capability, DeviceId, Password};
use cloude_pool::clock::{Clock, SystemClock, SystemWallClock, WallClock};
use cloude_pool::hosts::{Backend, LocalDiskConfig, Registry};
use cloude_pool::http::dav::{Dav, DavOptions};
use cloude_pool::http::server::{Limits, serve};
use cloude_pool::http::tls::{LoadedTls, TlsSource, load};
use cloude_pool::http::{LoginLimiter, LoginLimits, router};
use cloude_pool::namespace::{NamespacePath, NodeKind};
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions};
use common::{TestPool, metadata_path, raw_pool};

const USER: &str = "owner";
const PASSWORD: &str = "correct horse battery staple";
const ACCOUNTS: usize = 5;
const MIB: usize = 1 << 20;

/// rclone's name encoding for the characters and endings the server
/// refuses (docs/access-and-mounting.md section 6): they are stored as
/// look-alike Unicode characters instead.
const ENCODING: &str = "LtGt,DoubleQuote,Colon,Question,Asterisk,Pipe,BackSlash,Ctl,RightSpace,RightPeriod,InvalidUtf8,Dot";

/// The documented setup, with a short write-back delay and directory cache
/// so the tests do not wait minutes. The documented write-back is rclone's
/// default (5 s); 0 s loses renames racing small uploads (ADR 0011 section 4).
fn recommended() -> Vec<&'static str> {
    vec![
        "--vfs-cache-mode",
        "full",
        "--vfs-case-insensitive",
        "--webdav-encoding",
        ENCODING,
        "--vfs-write-back",
        "1s",
        "--dir-cache-time",
        "1s",
    ]
}

/// The rclone binary from `CLOUDE_POOL_RCLONE`.
fn rclone() -> PathBuf {
    let path = std::env::var_os("CLOUDE_POOL_RCLONE")
        .expect("set CLOUDE_POOL_RCLONE to an rclone binary to run the mount tests");
    let path = PathBuf::from(path);
    assert!(
        path.is_file(),
        "CLOUDE_POOL_RCLONE: {} is not a file",
        path.display()
    );
    assert!(
        Path::new("/dev/fuse").exists(),
        "the mount tests need /dev/fuse"
    );
    path
}

// ----------------------------------------------------------------- server

/// The pool with its accounts, and the HTTPS server in front of it.
struct Server {
    t: TestPool,
    roots: tempfile::TempDir,
    auth: Auth,
    addr: SocketAddr,
    /// The generated certificate, for rclone's `--ca-cert`.
    ca: PathBuf,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

/// A server that has stopped listening; its state stays on disk.
struct Down {
    t: TestPool,
    roots: tempfile::TempDir,
    addr: SocketAddr,
}

impl Server {
    async fn start() -> Self {
        Self::start_with_quota(4 << 30).await
    }

    async fn start_with_quota(quota: u64) -> Self {
        let t = TestPool::new().await;
        let roots = tempfile::tempdir().unwrap();
        let registry = Registry::new(&t.store);
        let ledger = CapacityLedger::new(&t.store);
        let host = common::target_host(&t.store, "home").await;
        for i in 0..ACCOUNTS {
            let root = roots.path().join(format!("a{i}"));
            std::fs::create_dir_all(&root).unwrap();
            let mut config = LocalDiskConfig::new(root);
            config.quota_bytes = Some(quota);
            config.max_objects = Some(1_000_000);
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
        let (auth, app) = open_app(&t).await;
        auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
            .await
            .unwrap();
        Self::listen(t, roots, auth, app, None).await
    }

    async fn listen(
        t: TestPool,
        roots: tempfile::TempDir,
        auth: Auth,
        app: Router,
        addr: Option<SocketAddr>,
    ) -> Self {
        let now = SystemWallClock.unix_ms().unwrap();
        let source = TlsSource::Generated {
            names: vec!["127.0.0.1".to_owned()],
        };
        let LoadedTls { config, .. } = load(&source, t.dir.path(), now).unwrap();
        let ca = t.dir.path().join("tls").join("self-signed.crt.pem");
        let listener =
            tokio::net::TcpListener::bind(addr.unwrap_or_else(|| ([127, 0, 0, 1], 0).into()))
                .await
                .unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve(listener, config, app, Limits::default(), async {
            let _ = stopped.await;
        }));
        Self {
            t,
            roots,
            auth,
            addr,
            ca,
            stop,
            task,
        }
    }

    /// Stops listening (open requests drain); mounts see the server gone.
    async fn down(self) -> Down {
        let _ = self.stop.send(());
        self.task.await.unwrap();
        Down {
            t: self.t,
            roots: self.roots,
            addr: self.addr,
        }
    }

    /// A daemon restart on the same port.
    async fn restart(self) -> Self {
        self.down().await.up().await
    }

    fn url(&self) -> String {
        format!("https://{}/dav/", self.addr)
    }

    /// A new device credential and its Basic password.
    async fn device(&self, name: &str, capability: Capability) -> (DeviceId, String) {
        let created = self
            .auth
            .create_device(name, capability, None)
            .await
            .unwrap();
        (created.device.id, created.password.to_text().to_string())
    }

    /// The committed size of a file, from the server's own namespace: what
    /// the server has committed, whatever a mount shows.
    async fn file_bytes(&self, path: &str) -> Option<u64> {
        let path = NamespacePath::parse(path).ok()?;
        self.t.ns.stat(&path).await.ok()?.size_bytes
    }

    async fn kind(&self, path: &str) -> Option<NodeKind> {
        let path = NamespacePath::parse(path).ok()?;
        Some(self.t.ns.stat(&path).await.ok()?.kind)
    }

    /// Names in a server directory, all pages.
    async fn names(&self, path: &str) -> Vec<String> {
        common::names(&self.t.ns, path).await
    }

    /// File versions in `state` ('staged', 'committed', 'abandoned').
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

    /// One HTTPS request as another client would send it.
    async fn request(
        &self,
        password: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, hyper::HeaderMap, String) {
        use http_body_util::BodyExt;
        use rustls::pki_types::pem::PemObject;
        let mut roots = rustls::RootCertStore::empty();
        for cert in rustls::pki_types::CertificateDer::pem_file_iter(&self.ca).unwrap() {
            roots.add(cert.unwrap()).unwrap();
        }
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect(self.addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .unwrap();
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls))
                .await
                .unwrap();
        tokio::spawn(connection);
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{password}"));
        let mut builder = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header("host", self.addr.to_string())
            .header("authorization", format!("Basic {basic}"))
            .header("content-length", body.len());
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder
            .body(http_body_util::Full::new(axum::body::Bytes::from(
                body.to_owned(),
            )))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }
}

impl Down {
    /// Opens everything again from disk and listens on the same port.
    async fn up(self) -> Server {
        let t = self.t.restart().await;
        let (auth, app) = open_app(&t).await;
        Server::listen(t, self.roots, auth, app, Some(self.addr)).await
    }
}

/// The router with WebDAV over a pool of every account, real clocks.
async fn open_app(t: &TestPool) -> (Auth, Router) {
    let wall: Arc<dyn WallClock> = Arc::new(SystemWallClock);
    let auth = Auth::new(&t.store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
    let backends = BackendSet::open_localdisk(&Registry::new(&t.store))
        .await
        .unwrap();
    let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
    let (pool, _) = Pool::open_with_clock(
        &t.store,
        keys,
        backends,
        PoolOptions::default(),
        Arc::clone(&wall),
    )
    .await
    .unwrap();
    let dav = Dav::new(&t.store, pool, Arc::clone(&wall), DavOptions::default());
    let mirrors = Arc::new(
        cloude_pool::mirrors::Mirrors::open(&t.store, dav.shared_pool())
            .await
            .unwrap(),
    );
    let limiter = LoginLimiter::new(
        LoginLimits::default(),
        Arc::new(SystemClock::new()) as Arc<dyn Clock>,
    );
    (
        auth.clone(),
        router(
            auth,
            wall,
            limiter,
            cloude_pool::http::AccountAdmin::new(
                &t.store,
                cloude_pool::plugins::PluginSet::builtin(),
            ),
            Some((dav, mirrors)),
            None,
        ),
    )
}

// ------------------------------------------------------------------ mount

/// One `rclone mount` of the server's `/dav/`.
struct Mount {
    dir: tempfile::TempDir,
    _cache: Option<tempfile::TempDir>,
    log: PathBuf,
    child: Option<Child>,
}

impl Mount {
    /// Mounts with its own cache directory and waits until the kernel shows
    /// the mount.
    async fn start(server: &Server, password: &str, args: &[&str]) -> Self {
        let cache = tempfile::tempdir().unwrap();
        let path = cache.path().to_owned();
        Self::start_in(server, password, &path, Some(cache), args).await
    }

    /// Mounts with a cache directory that outlives the mount.
    async fn start_with_cache(
        server: &Server,
        password: &str,
        cache: &Path,
        args: &[&str],
    ) -> Self {
        Self::start_in(server, password, cache, None, args).await
    }

    async fn start_in(
        server: &Server,
        password: &str,
        cache: &Path,
        owned: Option<tempfile::TempDir>,
        args: &[&str],
    ) -> Self {
        let rclone = rclone();
        let dir = tempfile::tempdir().unwrap();
        let log = cache.join("rclone.log");
        let config = cache.join("rclone.conf");
        std::fs::write(&config, "").unwrap();
        let obscured = obscure(&rclone, password);
        let child = Command::new(&rclone)
            .arg("mount")
            .arg(":webdav:")
            .arg(dir.path())
            .arg("--config")
            .arg(&config)
            .arg("--ca-cert")
            .arg(&server.ca)
            .arg("--cache-dir")
            .arg(cache)
            .arg("--log-file")
            .arg(&log)
            .args(if std::env::var_os("CLOUDE_POOL_MOUNT_DEBUG").is_some() {
                &["-vv", "--dump", "headers"][..]
            } else {
                &["-v"][..]
            })
            .args(args)
            .env("RCLONE_WEBDAV_URL", server.url())
            .env("RCLONE_WEBDAV_VENDOR", "other")
            .env("RCLONE_WEBDAV_USER", USER)
            .env("RCLONE_WEBDAV_PASS", obscured)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Only Go's goroutine dump on SIGQUIT (see `unmount`) goes here.
            .stderr(std::fs::File::create(cache.join("rclone.stderr")).unwrap())
            .spawn()
            .unwrap();
        let mut mount = Self {
            dir,
            _cache: owned,
            log,
            child: Some(child),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !is_mounted(&mount.path()) {
            if let Some(status) = mount.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("rclone exited with {status}:\n{}", mount.log_text());
            }
            assert!(
                Instant::now() < deadline,
                "no mount after 20 s:\n{}",
                mount.log_text()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        mount
    }

    fn path(&self) -> PathBuf {
        self.dir.path().to_owned()
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Unmounts and waits for rclone to exit; returns its log.
    async fn unmount(mut self) -> String {
        let path = self.path();
        let mut child = self.child.take().unwrap();
        fs(move || {
            let status = Command::new("fusermount3")
                .arg("-u")
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success(), "fusermount3 -u failed");
            let deadline = Instant::now() + Duration::from_secs(30);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() > deadline {
                    // Ask Go for a dump of every goroutine, for the report.
                    let _ = Command::new("kill")
                        .args(["-QUIT", &child.id().to_string()])
                        .status();
                    std::thread::sleep(Duration::from_secs(2));
                    return Err(child.id());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|pid| {
            let dump = std::fs::read_to_string(self.log.with_file_name("rclone.stderr"))
                .unwrap_or_default();
            let holders = holders(&self.path());
            panic!(
                "rclone {pid} did not exit within 30 s of the unmount; \
                 still referring to the mount: {holders:?}\n{dump}"
            )
        });
        self.log_text()
    }

    /// Kills rclone (SIGKILL: no cleanup, no pending uploads finished) and
    /// detaches the dead mount.
    async fn kill(mut self) {
        let path = self.path();
        let mut child = self.child.take().unwrap();
        fs(move || {
            child.kill().unwrap();
            child.wait().unwrap();
            let _ = Command::new("fusermount3").arg("-uz").arg(&path).status();
        })
        .await;
    }
}

impl Drop for Mount {
    /// Test cleanup only: a failed test must not leave a mount behind.
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = self.log_text();
            let tail = &log[log.floor_char_boundary(log.len().saturating_sub(32 * 1024))..];
            eprintln!("---- rclone log (last 32 KiB) ----\n{tail}");
        }
        if let Some(mut child) = self.child.take() {
            let _ = Command::new("fusermount3")
                .arg("-uz")
                .arg(self.dir.path())
                .status();
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// rclone's obscured form of `password`, made once per password: rclone
/// names its cache folder after the remote's settings, so a new obscured
/// value (they are randomized) would hide a previous mount's pending uploads,
/// as it would with a config that is re-created for every mount.
fn obscure(rclone: &Path, password: &str) -> String {
    static OBSCURED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
    let mut known = OBSCURED.lock().unwrap();
    if let Some((_, obscured)) = known.iter().find(|(p, _)| p == password) {
        return obscured.clone();
    }
    let obscured = obscure_once(rclone, password);
    known.push((password.to_owned(), obscured.clone()));
    obscured
}

fn obscure_once(rclone: &Path, password: &str) -> String {
    let mut child = Command::new(rclone)
        .args(["obscure", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(password.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Processes that still refer to `path` after its unmount: through a copy
/// of the mount in their mount namespace, their working directory, or an
/// open file. For the report of an rclone that does not exit.
fn holders(path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return out;
    };
    let wanted = path.to_str().unwrap_or_default();
    for entry in procs.flatten() {
        let pid = entry.file_name().to_string_lossy().into_owned();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        let mut how = Vec::new();
        if std::fs::read_to_string(dir.join("mountinfo"))
            .is_ok_and(|m| m.lines().any(|l| l.split(' ').nth(4) == Some(wanted)))
        {
            how.push("mount");
        }
        if std::fs::read_link(dir.join("cwd")).is_ok_and(|c| c.starts_with(path)) {
            how.push("cwd");
        }
        if std::fs::read_dir(dir.join("fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| t.starts_with(path)))
        }) {
            how.push("fd");
        }
        if !how.is_empty() {
            out.push(format!("{pid} {} {how:?}", comm.trim()));
        }
    }
    out
}

fn is_mounted(path: &Path) -> bool {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    let path = path.to_str().unwrap();
    mounts
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(path))
}

// ---------------------------------------------------------------- helpers

/// Runs blocking file operations off the runtime's workers: the server
/// answering them runs on the same runtime.
async fn fs<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

/// Waits until `check` holds, or fails with `what` after `secs` seconds.
async fn eventually<F: Future<Output = bool>>(secs: u64, what: &str, mut check: impl FnMut() -> F) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !check().await {
        assert!(Instant::now() < deadline, "after {secs} s: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Waits until the server has committed `path` with `size` bytes.
async fn committed(server: &Server, path: &str, size: u64, secs: u64) {
    let what = format!("{path} committed with {size} bytes");
    eventually(secs, &what, || async {
        server.file_bytes(path).await == Some(size)
    })
    .await;
}

/// Holds for `secs` seconds that the server has `path` at `expected`.
async fn stays(server: &Server, path: &str, expected: Option<u64>, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        assert_eq!(server.file_bytes(path).await, expected, "{path}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Every path below `root`, directories with a trailing `/`.
fn tree(root: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            if entry.file_type().unwrap().is_dir() {
                out.insert(format!("{relative}/"));
                walk(root, &path, out);
            } else {
                out.insert(relative);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, &mut out);
    out
}

/// Deterministic test content: `len` bytes from a seed, chunk by chunk.
struct Content {
    state: u64,
    left: usize,
}

impl Content {
    fn new(seed: u64, len: usize) -> Self {
        Self {
            state: seed | 1,
            left: len,
        }
    }
}

impl Read for Content {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.left) / 8 * 8;
        let n = if n == 0 { buf.len().min(self.left) } else { n };
        for chunk in buf[..n].chunks_mut(8) {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            chunk.copy_from_slice(&self.state.to_le_bytes()[..chunk.len()]);
        }
        self.left -= n;
        Ok(n)
    }
}

fn content(seed: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    Content::new(seed, len).read_to_end(&mut out).unwrap();
    out
}

fn write(path: PathBuf, bytes: &[u8]) -> impl FnOnce() -> std::io::Result<()> + Send + 'static {
    let bytes = bytes.to_vec();
    move || std::fs::write(path, bytes)
}

/// Writes `bytes` to `path` as an application that checks `close()` does:
/// coreutils `cp` reports a failed close, `std::fs::write` ignores it (and
/// tests cannot call `close` themselves without unsafe code).
fn write_checked(
    path: PathBuf,
    bytes: &[u8],
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    let bytes = bytes.to_vec();
    move || {
        let source = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(source.path(), bytes).unwrap();
        let out = Command::new("cp")
            .arg(source.path())
            .arg(&path)
            .output()
            .unwrap();
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    }
}

fn read(path: PathBuf) -> impl FnOnce() -> std::io::Result<Vec<u8>> + Send + 'static {
    move || std::fs::read(path)
}

/// Windows clients (rclone.exe with WinFsp), driven from WSL.
#[path = "mount/windows.rs"]
mod windows;

const LOCKINFO: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
    <D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/></D:lockscope>\
    <D:locktype><D:write/></D:locktype><D:owner>another client</D:owner></D:lockinfo>";

// ------------------------------------------------------------ directories

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn nested_and_empty_directories_survive_a_restart() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let mount = Mount::start(&server, &password, &recommended()).await;
    let root = mount.path();
    fs(move || {
        std::fs::create_dir_all(root.join("a/b/c"))?;
        std::fs::create_dir_all(root.join("a/empty"))?;
        std::fs::create_dir_all(root.join("x/y/z"))?;
        std::fs::create_dir(root.join("gone"))?;
        std::fs::write(root.join("a/b/c/f.txt"), b"f")
    })
    .await
    .unwrap();
    // Directories are created on the server at once, not written back.
    for dir in ["/a/empty", "/x/y/z", "/gone"] {
        assert_eq!(server.kind(dir).await, Some(NodeKind::Directory), "{dir}");
    }
    committed(&server, "/a/b/c/f.txt", 1, 30).await;
    let root = mount.path();
    fs(move || std::fs::remove_dir(root.join("gone")))
        .await
        .unwrap();
    assert_eq!(server.kind("/gone").await, None);
    mount.unmount().await;

    let server = server.restart().await;
    let mount = Mount::start(&server, &password, &recommended()).await;
    let root = mount.path();
    let (listed, file) = fs(move || (tree(&root), std::fs::read(root.join("a/b/c/f.txt")))).await;
    let expected: BTreeSet<String> = [
        "a/",
        "a/b/",
        "a/b/c/",
        "a/b/c/f.txt",
        "a/empty/",
        "x/",
        "x/y/",
        "x/y/z/",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(listed, expected);
    assert_eq!(file.unwrap(), b"f");
    mount.unmount().await;
}

// ------------------------------------------------------ cache and commit

/// Application close is acceptance into rclone's cache, not a server
/// commit: right after close the server has nothing; an unmount before the
/// upload leaves the file pending in the cache directory, and the next
/// mount with that cache uploads it (docs/access-and-mounting.md section 6).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn close_is_not_a_commit_and_pending_writes_survive_a_remount() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let cache = tempfile::tempdir().unwrap();
    // The documented write-back delay (rclone's default, 5 s).
    let args = [
        "--vfs-cache-mode",
        "full",
        "--vfs-case-insensitive",
        "--webdav-encoding",
        ENCODING,
    ];
    let mount = Mount::start_with_cache(&server, &password, cache.path(), &args).await;
    let data = content(1, 300_000);
    fs(write(mount.path().join("pending.bin"), &data))
        .await
        .unwrap();
    assert_eq!(
        server.file_bytes("/pending.bin").await,
        None,
        "close is not a commit"
    );
    let log = mount.unmount().await;
    assert!(
        log.contains("pending.bin: vfs cache: queuing for upload"),
        "{log}"
    );
    assert_eq!(server.file_bytes("/pending.bin").await, None);
    assert_eq!(server.versions_in("staged").await, 0);

    // The same cache directory: rclone uploads what was pending.
    let mount = Mount::start_with_cache(&server, &password, cache.path(), &args).await;
    committed(&server, "/pending.bin", data.len() as u64, 30).await;
    mount.unmount().await;
    // Read back by an independent client without a cache.
    let check = Mount::start(&server, &password, &["--vfs-cache-mode", "off"]).await;
    assert_eq!(
        fs(read(check.path().join("pending.bin"))).await.unwrap(),
        data
    );
    check.unmount().await;
}

/// Without a cache, rclone streams the PUT during the writes and close
/// waits for its answer: after close the server has committed, and a
/// refused commit is an error for the application (DAV-1, explicit
/// finalization).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn without_a_cache_close_waits_for_the_commit_and_reports_its_failure() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let (_, other) = server.device("desktop", Capability::ReadWrite).await;
    let args = ["--vfs-cache-mode", "off", "--dir-cache-time", "1s"];
    let mount = Mount::start(&server, &password, &args).await;
    let data = content(2, 3 * MIB);
    fs(write_checked(mount.path().join("direct.bin"), &data))
        .await
        .unwrap();
    assert_eq!(
        server.file_bytes("/direct.bin").await,
        Some(data.len() as u64)
    );

    // Another credential locks a file; writing it fails at close.
    let (status, _, _) = server
        .request(&other, "PUT", "/dav/held.txt", &[], "held")
        .await;
    assert_eq!(status, 201);
    let (status, _, _) = server
        .request(
            &other,
            "LOCK",
            "/dav/held.txt",
            &[("timeout", "Second-600")],
            LOCKINFO,
        )
        .await;
    assert_eq!(status, 200);
    // rclone retries the refused PUT inside its backend (10 tries) before
    // close returns the error.
    let started = Instant::now();
    let failed = fs(write_checked(mount.path().join("held.txt"), b"replaced")).await;
    println!("close failed after {:?}: {failed:?}", started.elapsed());
    assert!(
        failed.is_err_and(|e| e.contains("held.txt")),
        "the refused commit reaches the application"
    );
    assert_eq!(server.file_bytes("/held.txt").await, Some(4));
    eventually(10, "no staged version left", || async {
        server.versions_in("staged").await == 0
    })
    .await;
    mount.unmount().await;
}

// ------------------------------------------------------------- edit/save

/// Editors save by writing a temporary file and renaming it over the
/// original (gedit, vim with backupcopy=no), or keep a backup first
/// (LibreOffice). Either way the server ends with the new version under the
/// original name and no temporary names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn saving_through_a_temporary_file_and_rename_replaces_the_file() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let mount = Mount::start(&server, &password, &recommended()).await;
    let root = mount.path();
    fs(write(root.join("doc.txt"), b"version one"))
        .await
        .unwrap();
    fs(write(root.join("report.odt"), b"report one"))
        .await
        .unwrap();
    committed(&server, "/doc.txt", 11, 30).await;
    committed(&server, "/report.odt", 10, 30).await;

    let root = mount.path();
    fs(move || {
        std::fs::write(root.join(".doc.txt.swp"), b"version two!")?;
        std::fs::rename(root.join(".doc.txt.swp"), root.join("doc.txt"))?;
        std::fs::rename(root.join("report.odt"), root.join("report.odt~"))?;
        std::fs::write(root.join(".~lock.tmp"), b"report two, longer")?;
        std::fs::rename(root.join(".~lock.tmp"), root.join("report.odt"))?;
        std::fs::remove_file(root.join("report.odt~"))
    })
    .await
    .unwrap();
    committed(&server, "/doc.txt", 12, 30).await;
    committed(&server, "/report.odt", 18, 30).await;
    eventually(10, "only the saved names remain", || async {
        server.names("/").await == ["doc.txt", "report.odt"]
    })
    .await;
    mount.unmount().await;
    let check = Mount::start(&server, &password, &["--vfs-cache-mode", "off"]).await;
    assert_eq!(
        fs(read(check.path().join("doc.txt"))).await.unwrap(),
        b"version two!"
    );
    assert_eq!(
        fs(read(check.path().join("report.odt"))).await.unwrap(),
        b"report two, longer"
    );
    check.unmount().await;
}

/// A rename while the upload runs: rclone cancels the PUT and uploads again
/// under the new name. The cancelled PUT commits nothing (DAV-1 with a real
/// client), and the old version stays readable until the new one commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn a_rename_during_an_upload_restarts_it_and_commits_nothing_early() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let mount = Mount::start(&server, &password, &recommended()).await;
    fs(write(mount.path().join("doc.bin"), b"version one"))
        .await
        .unwrap();
    committed(&server, "/doc.bin", 11, 30).await;
    let data = content(3, 96 * MIB);
    fs(write(mount.path().join(".doc.bin.part"), &data))
        .await
        .unwrap();
    eventually(30, "the upload has started", || async {
        server.versions_in("staged").await > 0
    })
    .await;
    let root = mount.path();
    fs(move || std::fs::rename(root.join(".doc.bin.part"), root.join("doc.bin")))
        .await
        .unwrap();
    assert_eq!(
        server.file_bytes("/doc.bin").await,
        Some(11),
        "old version kept"
    );
    committed(&server, "/doc.bin", data.len() as u64, 120).await;
    eventually(10, "no staged version left", || async {
        server.versions_in("staged").await == 0
    })
    .await;
    assert_eq!(server.names("/").await, ["doc.bin"]);
    assert!(
        server.versions_in("abandoned").await >= 1,
        "the cancelled PUT was abandoned"
    );
    let log = mount.unmount().await;
    assert!(log.contains("vfs cache: upload canceled"), "{log}");
}

// ------------------------------------------------------------------ names

/// With the documented options, the mount agrees with the server's naming
/// profile: Unicode names round-trip exactly, characters the server refuses
/// are stored as look-alikes, and names differing only in case are one file
/// as on Windows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn names_follow_the_server_rules_with_the_documented_options() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let mount = Mount::start(&server, &password, &recommended()).await;
    let files = [
        ("Grüße 100% #1.txt", "Grüße 100% #1.txt"),
        ("cafe\u{301}.txt", "cafe\u{301}.txt"),
        ("🦀 crab & co.txt", "🦀 crab & co.txt"),
        ("-leading dash", "-leading dash"),
        ("a?b*c.txt", "a？b＊c.txt"),
        ("ends with dot.", "ends with dot．"),
        ("README.md", "README.md"),
    ];
    for (name, _) in files {
        fs(write(mount.path().join(name), name.as_bytes()))
            .await
            .unwrap();
    }
    // A second spelling of README.md is the same file, as on the server.
    fs(write(mount.path().join("Readme.md"), b"second"))
        .await
        .unwrap();
    for (name, stored) in files {
        let size = if name == "README.md" {
            6
        } else {
            name.len() as u64
        };
        committed(&server, &format!("/{stored}"), size, 30).await;
    }
    let mut stored: Vec<&str> = files.iter().map(|(_, s)| *s).collect();
    stored.sort_by_key(|s| s.to_lowercase());
    let mut on_server = server.names("/").await;
    on_server.sort_by_key(|s| s.to_lowercase());
    assert_eq!(on_server, stored);
    mount.unmount().await;

    // A fresh mount shows the names as written.
    let check = Mount::start(&server, &password, &recommended()).await;
    let listed = fs({
        let root = check.path();
        move || tree(&root)
    })
    .await;
    let expected: BTreeSet<String> = files.iter().map(|(n, _)| (*n).to_owned()).collect();
    assert_eq!(listed, expected);
    assert_eq!(
        fs(read(check.path().join("readme.MD"))).await.unwrap(),
        b"second"
    );
    check.unmount().await;
}

/// A default Linux mount is case-sensitive: writing `Readme.md` next to
/// `README.md` is refused by the server (409, owner decision M3-4), so the
/// existing file is kept and the new one stays pending in the client.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn without_the_case_option_a_case_variant_never_replaces_the_file() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let args = ["--vfs-cache-mode", "full", "--vfs-write-back", "1s"];
    let mount = Mount::start(&server, &password, &args).await;
    fs(write(mount.path().join("README.md"), b"the original"))
        .await
        .unwrap();
    committed(&server, "/README.md", 12, 30).await;
    fs(write(mount.path().join("Readme.md"), b"other"))
        .await
        .unwrap();
    // rclone also sends a DELETE of `Readme.md` after each refused upload;
    // that is refused too (409), so README.md stays.
    stays(&server, "/README.md", Some(12), 6).await;
    assert_eq!(server.names("/").await, ["README.md"]);
    let log = mount.unmount().await;
    assert!(
        log.contains("Readme.md: Failed to copy") && log.contains("409"),
        "{log}"
    );
}

// ------------------------------------------------------------- large files

/// A file over several stripes round-trips byte for byte, and reads at
/// arbitrary offsets through a mount without a cache (ranged GETs) match.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn large_files_round_trip_and_read_at_any_offset() {
    const LEN: usize = 200 * MIB + 12_345;
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let mount = Mount::start(&server, &password, &recommended()).await;
    let path = mount.path().join("big.bin");
    let started = Instant::now();
    fs(move || {
        let mut file = std::fs::File::create(path)?;
        std::io::copy(&mut Content::new(4, LEN), &mut file)?;
        file.sync_all()
    })
    .await
    .unwrap();
    committed(&server, "/big.bin", LEN as u64, 300).await;
    println!("200 MiB written and committed in {:?}", started.elapsed());
    mount.unmount().await;

    let check = Mount::start(&server, &password, &["--vfs-cache-mode", "off"]).await;
    let path = check.path().join("big.bin");
    let started = Instant::now();
    fs(move || {
        let mut file = std::fs::File::open(path).unwrap();
        let mut expected = Content::new(4, LEN);
        let (mut got, mut want) = (vec![0u8; MIB], vec![0u8; MIB]);
        let mut offset = 0usize;
        loop {
            let n = file.read(&mut got).unwrap();
            if n == 0 {
                break;
            }
            expected.read_exact(&mut want[..n]).unwrap();
            assert!(got[..n] == want[..n], "mismatch in the MiB at {offset}");
            offset += n;
        }
        assert_eq!(offset, LEN);
        let all = content(4, LEN);
        for (at, len) in [
            (0, 10),
            (MIB - 3, 64 * 1024),
            (64 * MIB - 1, 2),
            (96 * MIB - 7, 100_000),
            (150 * MIB + 1, 1),
            (LEN - 100, 100),
        ] {
            let mut buf = vec![0u8; len];
            file.seek(SeekFrom::Start(at as u64)).unwrap();
            file.read_exact(&mut buf).unwrap();
            assert!(buf == all[at..at + len], "range {at}+{len}");
        }
    })
    .await;
    println!("read back and checked in {:?}", started.elapsed());
    check.unmount().await;
}

// ------------------------------------------------------ several clients

/// Two devices: each sees the other's files once its directory cache
/// expires, and concurrent writes of one file leave one whole version.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn two_clients_see_each_other_and_concurrent_writes_keep_one_version() {
    let server = Server::start().await;
    let (_, laptop) = server.device("laptop", Capability::ReadWrite).await;
    let (_, desktop) = server.device("desktop", Capability::ReadWrite).await;
    let a = Mount::start(&server, &laptop, &recommended()).await;
    let b = Mount::start(&server, &desktop, &recommended()).await;
    fs(write(a.path().join("from-a.txt"), b"hello from a"))
        .await
        .unwrap();
    committed(&server, "/from-a.txt", 12, 30).await;
    let b_file = b.path().join("from-a.txt");
    eventually(15, "b sees a's file", || {
        let path = b_file.clone();
        async move { fs(move || std::fs::read(path).ok()).await.as_deref() == Some(b"hello from a") }
    })
    .await;

    let small = vec![0xAA; MIB];
    let large = vec![0xBB; 2 * MIB];
    let (one, two) = tokio::join!(
        fs(write(a.path().join("same.bin"), &small)),
        fs(write(b.path().join("same.bin"), &large))
    );
    one.unwrap();
    two.unwrap();
    eventually(30, "both uploads done", || async {
        server.versions_in("committed").await >= 3 && server.versions_in("staged").await == 0
    })
    .await;
    let size = server.file_bytes("/same.bin").await.unwrap();
    assert!(size == MIB as u64 || size == 2 * MIB as u64, "{size}");
    let winner = if size == MIB as u64 { &small } else { &large };
    a.unmount().await;
    b.unmount().await;
    let check = Mount::start(&server, &laptop, &["--vfs-cache-mode", "off"]).await;
    assert_eq!(
        &fs(read(check.path().join("same.bin"))).await.unwrap(),
        winner
    );
    check.unmount().await;
}

/// The server closes kept-alive connections that stay idle for its header
/// timeout (30 s). A mount that was idle for longer reconnects: a read of
/// content it never fetched and a new upload both work (M3-5).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn after_an_idle_period_longer_than_the_header_timeout_the_mount_works() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let earlier = "written before the mount";
    let (status, _, _) = server
        .request(&password, "PUT", "/dav/earlier.txt", &[], earlier)
        .await;
    assert_eq!(status, 201);
    let mount = Mount::start(&server, &password, &recommended()).await;
    fs(write(mount.path().join("a.txt"), b"first"))
        .await
        .unwrap();
    committed(&server, "/a.txt", 5, 30).await;

    // Longer than the header timeout: every connection rclone kept is gone.
    let idle = cloude_pool::http::server::Limits::default().header_timeout;
    tokio::time::sleep(idle + Duration::from_secs(10)).await;

    assert_eq!(
        fs(read(mount.path().join("earlier.txt"))).await.unwrap(),
        earlier.as_bytes()
    );
    fs(write(mount.path().join("a.txt"), b"second, longer"))
        .await
        .unwrap();
    committed(&server, "/a.txt", 14, 30).await;
    mount.unmount().await;
}

/// Another credential's lock holds rclone's upload back (423) without
/// touching the file, also across a server restart; once unlocked, rclone's
/// retry commits it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn a_lock_from_another_client_holds_uploads_back_until_released() {
    let server = Server::start().await;
    let (_, laptop) = server.device("laptop", Capability::ReadWrite).await;
    let (_, editor) = server.device("editor", Capability::ReadWrite).await;
    let (status, _, _) = server
        .request(&editor, "PUT", "/dav/shared.txt", &[], "draft")
        .await;
    assert_eq!(status, 201);
    let (status, headers, _) = server
        .request(
            &editor,
            "LOCK",
            "/dav/shared.txt",
            &[("timeout", "Second-3600")],
            LOCKINFO,
        )
        .await;
    assert_eq!(status, 200);
    let token = headers["lock-token"].to_str().unwrap().to_owned();

    let mount = Mount::start(&server, &laptop, &recommended()).await;
    fs(write(mount.path().join("shared.txt"), b"laptop's text"))
        .await
        .unwrap();
    stays(&server, "/shared.txt", Some(5), 4).await;
    // The lock is persistent: a restart does not release it.
    let server = server.restart().await;
    stays(&server, "/shared.txt", Some(5), 4).await;
    let (status, _, _) = server
        .request(
            &editor,
            "UNLOCK",
            "/dav/shared.txt",
            &[("lock-token", &token)],
            "",
        )
        .await;
    assert_eq!(status, 204);
    committed(&server, "/shared.txt", 13, 90).await;
    // rclone retries 423 inside its WebDAV backend (logged at debug level
    // only); one of those retries commits once the lock is gone.
    mount.unmount().await;
}

// -------------------------------------------------- outages and failures

/// The server goes away and comes back on the same address. With the
/// documented directory cache (rclone's default, 5 min), writes made in
/// between wait in rclone's cache and are uploaded after the restart. Once a
/// directory's cache has expired, creating a file in it fails at once (EIO):
/// rclone must ask the server first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn writes_during_a_server_outage_are_uploaded_after_it() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let mut args = recommended();
    let at = args.iter().position(|a| *a == "--dir-cache-time").unwrap();
    args[at + 1] = "5m";
    let mount = Mount::start(&server, &password, &args).await;
    let short = Mount::start(&server, &password, &recommended()).await;
    fs(write(mount.path().join("before.txt"), b"before"))
        .await
        .unwrap();
    committed(&server, "/before.txt", 6, 30).await;
    let listed = fs({
        let root = mount.path();
        move || tree(&root)
    })
    .await;
    assert!(listed.contains("before.txt"));

    let down = server.down().await;
    fs(write(mount.path().join("during.txt"), b"during the outage"))
        .await
        .unwrap();
    fs(write(mount.path().join("before.txt"), b"changed during"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let refused = fs(write(short.path().join("short.txt"), b"x")).await;
    assert_eq!(
        refused.map_err(|e| e.raw_os_error()),
        Err(Some(5)),
        "EIO with an expired directory cache"
    );
    let server = down.up().await;
    assert_eq!(
        server.file_bytes("/during.txt").await,
        None,
        "nothing while down"
    );
    committed(&server, "/during.txt", 17, 90).await;
    committed(&server, "/before.txt", 14, 90).await;
    assert_eq!(server.file_bytes("/short.txt").await, None);
    mount.unmount().await;
    short.unmount().await;
}

/// An overwrite the server refuses (here: the accounts are too small, 507)
/// keeps the previous version. rclone deletes the target after each failed
/// upload; the server refuses that cleanup DELETE (owner decision M3-4), so
/// the old version stays while rclone keeps retrying.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn a_refused_overwrite_keeps_the_previous_version() {
    let server = Server::start_with_quota(8 << 20).await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let mount = Mount::start(&server, &password, &recommended()).await;
    fs(write(mount.path().join("doc.bin"), b"version one"))
        .await
        .unwrap();
    committed(&server, "/doc.bin", 11, 30).await;
    fs(write(mount.path().join("doc.bin"), &content(6, 40 * MIB)))
        .await
        .unwrap();
    stays(&server, "/doc.bin", Some(11), 8).await;
    // rclone's backend retries the PUT ten times, each followed by its
    // cleanup DELETE, before the VFS logs the failed try.
    eventually(120, "rclone gives up its first try", || async {
        mount
            .log_text()
            .contains("doc.bin: vfs cache: failed to upload try #1")
    })
    .await;
    assert_eq!(server.file_bytes("/doc.bin").await, Some(11));
    mount.unmount().await;
    let check = Mount::start(&server, &password, &["--vfs-cache-mode", "off"]).await;
    assert_eq!(
        fs(read(check.path().join("doc.bin"))).await.unwrap(),
        b"version one"
    );
    check.unmount().await;
}

/// rclone killed mid-upload: the server keeps the old version and abandons
/// the partial one; nothing of the new content is committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn a_client_killed_mid_upload_leaves_the_old_version() {
    let server = Server::start().await;
    let (_, password) = server.device("laptop", Capability::ReadWrite).await;
    let mount = Mount::start(&server, &password, &recommended()).await;
    fs(write(mount.path().join("doc.bin"), b"version one"))
        .await
        .unwrap();
    committed(&server, "/doc.bin", 11, 30).await;
    let data = content(5, 96 * MIB);
    fs(write(mount.path().join("doc.bin"), &data))
        .await
        .unwrap();
    eventually(30, "the upload has started", || async {
        server.versions_in("staged").await > 0
    })
    .await;
    mount.kill().await;
    eventually(15, "the partial upload is abandoned", || async {
        server.versions_in("staged").await == 0
    })
    .await;
    assert_eq!(server.file_bytes("/doc.bin").await, Some(11));
    assert_eq!(server.versions_in("abandoned").await, 1);
}

// ------------------------------------------------------------- credentials

/// A revoked device can neither read new content nor change anything; what
/// rclone already cached stays readable on that machine (a client-local
/// limitation, docs/access-and-mounting.md section 7).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn a_revoked_device_stops_but_its_cache_remains() {
    let server = Server::start().await;
    let (laptop_id, laptop) = server.device("laptop", Capability::ReadWrite).await;
    let (_, desktop) = server.device("desktop", Capability::ReadWrite).await;
    let a = Mount::start(&server, &laptop, &recommended()).await;
    fs(write(a.path().join("cached.txt"), b"seen by the laptop"))
        .await
        .unwrap();
    committed(&server, "/cached.txt", 18, 30).await;
    let b = Mount::start(&server, &desktop, &recommended()).await;
    fs(write(b.path().join("new.txt"), b"never seen by the laptop"))
        .await
        .unwrap();
    committed(&server, "/new.txt", 24, 30).await;

    server.auth.revoke_device(laptop_id).await.unwrap();
    // Let rclone's directory cache expire so it asks the server again.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let root = a.path();
    let new = fs(move || std::fs::read(root.join("new.txt"))).await;
    assert!(new.is_err(), "no new content after revocation: {new:?}");
    let root = a.path();
    let mkdir = fs(move || std::fs::create_dir(root.join("dir"))).await;
    assert!(mkdir.is_err(), "no directory after revocation");
    fs(write(a.path().join("late.txt"), b"late")).await.ok();
    stays(&server, "/late.txt", None, 4).await;
    assert_eq!(server.kind("/dir").await, None);
    let root = a.path();
    // rclone serves what it cached without asking the server: the
    // documented client-local limitation of revocation.
    let cached = fs(move || std::fs::read(root.join("cached.txt"))).await;
    assert_eq!(cached.unwrap(), b"seen by the laptop");
    a.unmount().await;
    // The other device is unaffected.
    fs(write(b.path().join("still.txt"), b"ok")).await.unwrap();
    committed(&server, "/still.txt", 2, 30).await;
    b.unmount().await;
}

/// A read-only device reads, and the server refuses each of its changes;
/// rclone's cache may accept a write locally, but it is never committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs FUSE and CLOUDE_POOL_RCLONE"]
async fn a_read_only_device_changes_nothing_on_the_server() {
    let server = Server::start().await;
    let (_, writer) = server.device("laptop", Capability::ReadWrite).await;
    let (_, reader) = server.device("viewer", Capability::ReadOnly).await;
    let w = Mount::start(&server, &writer, &recommended()).await;
    let root = w.path();
    fs(move || {
        std::fs::create_dir(root.join("dir"))?;
        std::fs::write(root.join("dir/x.txt"), b"keep me")
    })
    .await
    .unwrap();
    committed(&server, "/dir/x.txt", 7, 30).await;
    w.unmount().await;

    let r = Mount::start(&server, &reader, &recommended()).await;
    assert_eq!(
        fs(read(r.path().join("dir/x.txt"))).await.unwrap(),
        b"keep me"
    );
    let root = r.path();
    let refused = fs(move || {
        [
            std::fs::create_dir(root.join("new-dir")).is_err(),
            std::fs::remove_file(root.join("dir/x.txt")).is_err(),
            std::fs::rename(root.join("dir/x.txt"), root.join("dir/y.txt")).is_err(),
        ]
    })
    .await;
    assert_eq!(refused, [true; 3], "mkdir, delete, rename refused");
    fs(write(r.path().join("dir/x.txt"), b"changed")).await.ok();
    fs(write(r.path().join("new.txt"), b"new")).await.ok();
    stays(&server, "/dir/x.txt", Some(7), 4).await;
    assert_eq!(server.file_bytes("/new.txt").await, None);
    assert_eq!(server.names("/").await, ["dir"]);
    assert_eq!(server.names("/dir").await, ["x.txt"]);
    let log = r.unmount().await;
    assert!(log.contains("403"), "{log}");
}
