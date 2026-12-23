//! Outages, a drain, and a lost account seen through a real rclone mount
//! (M7-6). Server and mount run on the system the test is built for, so on
//! Windows this is a mount against a server running on Windows; `mount.rs`
//! runs the server on Linux only. Plain file operations on both.
//!
//! Needs an rclone binary of this system in `CLOUDE_POOL_RCLONE`, and FUSE
//! (Linux) or WinFsp (Windows):
//! `cargo test --test mount_upkeep -- --ignored`

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cloude_pool::auth::{Auth, AuthPolicy, Capability, Password};
use cloude_pool::clock::{SystemClock, SystemWallClock, WallClock};
use cloude_pool::hosts::HostId;
use cloude_pool::http::dav::{Dav, DavOptions};
use cloude_pool::http::server::{Limits, serve};
use cloude_pool::http::tls::{TlsSource, load};
use cloude_pool::http::{AccountAdmin, LoginLimiter, LoginLimits, router};
use cloude_pool::namespace::{Actor, MirrorChoice};
use cloude_pool::plugins::PluginSet;
use common::mirror::World;
use common::{data, p};

const USER: &str = "owner";

/// The server of a [`World`] over loopback TLS.
struct Server {
    addr: SocketAddr,
    ca: PathBuf,
    auth: Auth,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start(w: &World, addr: Option<SocketAddr>) -> Self {
        let store = &w.t().store;
        let wall: Arc<dyn WallClock> = Arc::new(SystemWallClock);
        let auth = Auth::new(store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
        let pool = Arc::clone(w.pool.as_ref().unwrap());
        let dav = Dav::new(store, pool, Arc::clone(&wall), DavOptions::default());
        let limiter = LoginLimiter::new(LoginLimits::default(), Arc::new(SystemClock::new()));
        let app = router(
            auth.clone(),
            wall,
            limiter,
            AccountAdmin::new(store, PluginSet::builtin()),
            Some((dav, Arc::clone(w.mirrors.as_ref().unwrap()))),
            None,
        );
        let source = TlsSource::Generated {
            names: vec!["127.0.0.1".to_owned()],
        };
        let dir = w.t().dir.path();
        let tls = load(&source, dir, SystemWallClock.unix_ms().unwrap()).unwrap();
        let addr = addr.unwrap_or_else(|| ([127, 0, 0, 1], 0).into());
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve(listener, tls.config, app, Limits::default(), async {
            let _ = stopped.await;
        }));
        Self {
            addr,
            ca: dir.join("tls").join("self-signed.crt.pem"),
            auth,
            stop,
            task,
        }
    }

    /// Creates the owner and a device; returns its password as rclone wants it.
    async fn credential(&self) -> String {
        let rclone = rclone();
        let password = Password::new("correct horse battery staple").unwrap();
        self.auth.create_owner(USER, &password).await.unwrap();
        let device = self
            .auth
            .create_device("mount", Capability::ReadWrite, None)
            .await
            .unwrap();
        let mut obscure = Command::new(&rclone)
            .args(["obscure", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = obscure.stdin.take().unwrap();
        let text = device.password.to_text();
        stdin.write_all(text.as_bytes()).unwrap();
        drop(stdin);
        let obscured = obscure.wait_with_output().unwrap().stdout;
        String::from_utf8(obscured).unwrap().trim().to_owned()
    }

    async fn stop(self) -> SocketAddr {
        let _ = self.stop.send(());
        self.task.await.unwrap();
        self.addr
    }
}

fn rclone() -> std::ffi::OsString {
    std::env::var_os("CLOUDE_POOL_RCLONE").expect("set CLOUDE_POOL_RCLONE to this system's rclone")
}

struct Mount {
    dir: tempfile::TempDir,
    child: Child,
}

impl Mount {
    /// Mounts with the documented options, the delays shortened.
    async fn start(server: &Server, credential: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("rclone.conf"), "").unwrap();
        // WinFsp makes the folder itself, FUSE needs it.
        if cfg!(unix) {
            std::fs::create_dir(dir.path().join("m")).unwrap();
        }
        let child = Command::new(rclone())
            .args(["mount", ":webdav:"])
            .arg(dir.path().join("m"))
            .arg("--config")
            .arg(dir.path().join("rclone.conf"))
            .arg("--ca-cert")
            .arg(&server.ca)
            .arg("--cache-dir")
            .arg(dir.path().join("cache"))
            .arg("--log-file")
            .arg(dir.path().join("rclone.log"))
            .args(["--vfs-cache-mode", "full", "--vfs-case-insensitive"])
            .args(["--vfs-write-back", "1s", "--dir-cache-time", "1s"])
            // Errors reach the program soon instead of after minutes.
            .args(["--low-level-retries", "2", "--retries", "1"])
            .env("RCLONE_WEBDAV_URL", format!("https://{}/dav/", server.addr))
            .env("RCLONE_WEBDAV_VENDOR", "other")
            .env("RCLONE_WEBDAV_USER", USER)
            .env("RCLONE_WEBDAV_PASS", credential)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut mount = Self { dir, child };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !mount.is_mounted() {
            let gone = mount.child.try_wait().unwrap();
            let log = mount.dir.path().join("rclone.log");
            let log = std::fs::read_to_string(log).unwrap_or_default();
            assert!(gone.is_none() && Instant::now() < deadline, "{log}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        mount
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join("m").join(rel)
    }

    fn is_mounted(&self) -> bool {
        let point = self.path("");
        if cfg!(unix) {
            let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
            let point = point.to_str().unwrap().trim_end_matches('/');
            mounts
                .lines()
                .any(|line| line.split(' ').nth(4) == Some(point))
        } else {
            std::fs::read_dir(point).is_ok()
        }
    }
}

impl Drop for Mount {
    /// Everything of interest is committed by then.
    fn drop(&mut self) {
        if cfg!(unix) {
            let point = self.path("");
            let _ = Command::new("fusermount3").arg("-uz").arg(point).status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Blocking file operations, off the runtime's workers: the server needs them.
async fn fs<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.unwrap()
}

async fn read(path: PathBuf) -> std::io::Result<Vec<u8>> {
    fs(move || std::fs::read(path)).await
}

async fn write(path: PathBuf, bytes: Vec<u8>) {
    fs(move || std::fs::write(path, bytes)).await.unwrap();
}

/// Waits until the server has committed `len` bytes at `path`.
async fn committed(w: &World, path: &str, len: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let node = w.t().ns.stat(&p(path)).await;
        if node.is_ok_and(|n| n.size_bytes == Some(len as u64)) {
            return;
        }
        assert!(Instant::now() < deadline, "{path} is not committed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Runs mirror jobs until a pass finds nothing to do.
async fn settle(w: &World) {
    for _ in 0..20 {
        let now = SystemWallClock.unix_ms().unwrap();
        if w.mirrors().step(now).await.unwrap().is_empty() {
            return;
        }
    }
    panic!("jobs do not end: {:?}", w.job_states().await);
}

async fn world(hosts: &[(&str, usize)]) -> (World, Vec<HostId>) {
    let mut w = World::new().await;
    let mut ids = Vec::new();
    for (label, accounts) in hosts {
        let host = w.host(label, *accounts).await;
        w.choose("/", host, Some(MirrorChoice::Include)).await;
        ids.push(host);
    }
    w.open().await;
    (w, ids)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs CLOUDE_POOL_RCLONE and FUSE or WinFsp"]
async fn everyday_file_work_and_a_server_restart() {
    let (mut w, _) = world(&[("A", 5)]).await;
    let server = Server::start(&w, None).await;
    let credential = server.credential().await;
    let mount = Mount::start(&server, &credential).await;
    let large = data(20_000_000, 1);
    let deep = mount.path("a/b c/ü");
    fs(move || std::fs::create_dir_all(deep)).await.unwrap();
    write(mount.path("a/b c/ü/large.bin"), large.clone()).await;
    write(mount.path("a/note.txt"), b"first".to_vec()).await;
    committed(&w, "/a/b c/ü/large.bin", large.len()).await;
    committed(&w, "/a/note.txt", 5).await;

    // Saved as programs do: a new file takes the place of the old one.
    write(mount.path("a/note.tmp"), b"second".to_vec()).await;
    let (from, to) = (mount.path("a/note.tmp"), mount.path("a/note.txt"));
    fs(move || std::fs::rename(from, to)).await.unwrap();
    committed(&w, "/a/note.txt", 6).await;
    assert!(w.t().ns.stat(&p("/a/note.tmp")).await.is_err());

    let addr = server.stop().await;
    w.restart().await;
    let server = Server::start(&w, Some(addr)).await;
    // Written on the server, so the mount's cache does not hold it.
    let fresh = data(9_000_000, 2);
    w.put("/a/fresh.bin", &fresh).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let path = mount.path("a/fresh.bin");
    let part = fs(move || {
        let mut file = std::fs::File::open(path)?;
        file.seek(SeekFrom::Start(7_654_321))?;
        let mut part = vec![0; 100_000];
        file.read_exact(&mut part).map(|()| part)
    });
    assert!(part.await.unwrap() == fresh[7_654_321..7_754_321]);
    assert_eq!(read(mount.path("a/note.txt")).await.unwrap(), b"second");
    let note = mount.path("a/note.txt");
    fs(move || std::fs::remove_file(note)).await.unwrap();
    assert!(w.t().ns.stat(&p("/a/note.txt")).await.is_err());
    drop(mount);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs CLOUDE_POOL_RCLONE and FUSE or WinFsp"]
async fn outages_a_drain_and_a_lost_account() {
    let (w, ids) = world(&[("A", 6), ("B", 5)]).await;
    let (a, b) = (ids[0], ids[1]);
    // Put on the server, so that every first read comes from there.
    let old: Vec<Vec<u8>> = (0..6).map(|i| data(3_000_000, i)).collect();
    for (i, bytes) in old.iter().enumerate() {
        w.put(&format!("/old{i}"), bytes).await;
    }
    let server = Server::start(&w, None).await;
    let credential = server.credential().await;
    let mount = Mount::start(&server, &credential).await;

    // One whole host is out: reading and writing go on.
    w.set_down(a, true);
    assert!(read(mount.path("old0")).await.unwrap() == old[0]);
    let new = data(3_000_000, 10);
    write(mount.path("new0"), new.clone()).await;
    committed(&w, "/new0", new.len()).await;

    // Both are out: an error, never wrong or missing content, and the files
    // stay listed.
    w.set_down(b, true);
    assert!(read(mount.path("old1")).await.is_err());
    let root = mount.path("");
    let listed = fs(move || std::fs::read_dir(root).unwrap().count()).await;
    assert_eq!(listed, 7);
    w.set_down(a, false);
    w.set_down(b, false);
    assert!(read(mount.path("old1")).await.unwrap() == old[1]);
    settle(&w).await;

    // An account is emptied while files are read and written.
    let account = w.accounts(a)[0];
    let system = Actor::system();
    w.mirrors().start_drain(account, &system).await.unwrap();
    let work = async {
        assert!(read(mount.path("old2")).await.unwrap() == old[2]);
        write(mount.path("new1"), new.clone()).await;
        committed(&w, "/new1", new.len()).await;
        assert!(read(mount.path("old3")).await.unwrap() == old[3]);
    };
    tokio::join!(settle(&w), work);
    settle(&w).await;
    let left = w.mirrors().leaving(account).await.unwrap().unwrap();
    assert_eq!((left.to_move, left.others), (0, 0));

    // Another one is lost for good: replaced on A from what is left.
    let lost = w.accounts(b)[1];
    std::fs::remove_dir_all(w.roots.path().join("B-1")).unwrap();
    let seen = w.mirrors().loss_preview(lost).await.unwrap();
    assert!(seen.impact.unreadable.is_empty());
    let declared = w.mirrors().declare_lost(lost, seen.token, &system).await;
    declared.unwrap();
    assert!(read(mount.path("old4")).await.unwrap() == old[4]);
    w.set_down(a, true);
    assert!(read(mount.path("old5")).await.unwrap() == old[5], "B alone");
    w.set_down(a, false);
    write(mount.path("new2"), new.clone()).await;
    committed(&w, "/new2", new.len()).await;
    // With an empty cache, all of it comes from the server.
    drop(mount);
    let fresh = Mount::start(&server, &credential).await;
    for i in 0..3 {
        assert!(read(fresh.path(&format!("new{i}"))).await.unwrap() == new);
    }
    drop(fresh);
    server.stop().await;
}
