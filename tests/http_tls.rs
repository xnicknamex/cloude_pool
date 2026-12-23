//! TLS certificates and the HTTPS listener on loopback: generated and owner
//! certificates, HTTPS-only serving, the connection bound, graceful
//! shutdown, and the `serve` binary. No traffic leaves 127.0.0.1.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes_body::{https, https_get, https_post_form};
use cloude_pool::auth::{Auth, AuthPolicy, Password};
use cloude_pool::clock::{SystemClock, SystemWallClock, WallClock};
use cloude_pool::http::server::{Limits, serve};
use cloude_pool::http::tls::{CertOrigin, LoadedTls, TlsError, TlsSource, load};
use cloude_pool::http::{LoginLimiter, LoginLimits};
use common::TestPool;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const DAY_MS: i64 = 86_400_000;
const NOW_MS: i64 = 1_800_000_000_000;
const USER: &str = "owner";
const PASSWORD: &str = "correct horse battery staple";

fn generated(names: &[&str]) -> TlsSource {
    TlsSource::Generated {
        names: names.iter().map(|s| s.to_string()).collect(),
    }
}

fn cert_path(state: &Path) -> std::path::PathBuf {
    state.join("tls").join("self-signed.crt.pem")
}

fn trust(path: &Path) -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(path).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    roots
}

/// A small HTTPS client for the tests: one request per connection.
mod bytes_body {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::Bytes;
    use axum::http::{HeaderMap, Request, StatusCode, header};
    use http_body_util::{BodyExt, Full};
    use hyper_util::rt::TokioIo;
    use rustls::pki_types::ServerName;
    use tokio::net::TcpStream;
    use tokio_rustls::TlsConnector;

    pub struct Reply {
        pub status: StatusCode,
        pub headers: HeaderMap,
        pub body: String,
        pub alpn: Option<Vec<u8>>,
        pub key_exchange: Option<String>,
    }

    pub fn connector(roots: rustls::RootCertStore) -> TlsConnector {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        TlsConnector::from(Arc::new(config))
    }

    pub async fn send(
        addr: SocketAddr,
        roots: rustls::RootCertStore,
        name: &str,
        request: Request<Full<Bytes>>,
    ) -> Result<Reply, Box<dyn std::error::Error + Send + Sync>> {
        let tcp = TcpStream::connect(addr).await?;
        let tls = connector(roots)
            .connect(ServerName::try_from(name.to_owned())?, tcp)
            .await?;
        let alpn = tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
        let key_exchange = tls
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .map(|group| format!("{:?}", group.name()));
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
        let driver = tokio::spawn(connection);
        let response = sender.send_request(request).await?;
        let (parts, body) = response.into_parts();
        let body = body.collect().await?.to_bytes();
        drop(sender);
        let _ = driver.await;
        Ok(Reply {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8(body.to_vec())?,
            alpn,
            key_exchange,
        })
    }

    pub async fn https_get(
        addr: SocketAddr,
        roots: rustls::RootCertStore,
        path: &str,
        cookie: Option<&str>,
    ) -> Result<Reply, Box<dyn std::error::Error + Send + Sync>> {
        let mut builder =
            Request::get(path).header(header::HOST, format!("localhost:{}", addr.port()));
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, cookie);
        }
        send(
            addr,
            roots,
            "localhost",
            builder.body(Full::new(Bytes::new()))?,
        )
        .await
    }

    /// Any request, from our own origin, with extra headers.
    pub async fn https(
        addr: SocketAddr,
        roots: rustls::RootCertStore,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<Reply, Box<dyn std::error::Error + Send + Sync>> {
        let host = format!("localhost:{}", addr.port());
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, &host)
            .header(header::ORIGIN, format!("https://{host}"));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        send(
            addr,
            roots,
            "localhost",
            builder.body(Full::new(Bytes::from(body)))?,
        )
        .await
    }

    pub async fn https_post_form(
        addr: SocketAddr,
        roots: rustls::RootCertStore,
        path: &str,
        body: String,
    ) -> Result<Reply, Box<dyn std::error::Error + Send + Sync>> {
        let host = format!("localhost:{}", addr.port());
        let request = Request::post(path)
            .header(header::HOST, &host)
            .header(header::ORIGIN, format!("https://{host}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Full::new(Bytes::from(body)))?;
        send(addr, roots, "localhost", request).await
    }
}

// ---------------------------------------------------------------- certificates

#[test]
fn a_generated_certificate_is_kept_renewed_and_protected() {
    let state = tempfile::tempdir().unwrap();
    let source = generated(&["localhost", "127.0.0.1"]);
    let first = load(&source, state.path(), NOW_MS).unwrap();
    assert!(matches!(
        first.origin,
        CertOrigin::Generated { created: true, .. }
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state.path().join("tls")), 0o700);
        assert_eq!(mode(&state.path().join("tls/self-signed.key.pem")), 0o600);
    }

    // Reused across restarts, in any name order.
    let again = load(
        &generated(&["127.0.0.1", "LOCALHOST"]),
        state.path(),
        NOW_MS + DAY_MS,
    )
    .unwrap();
    assert!(matches!(
        again.origin,
        CertOrigin::Generated { created: false, .. }
    ));
    assert_eq!(again.fingerprint, first.fingerprint);

    // New names, or nearing expiry (730 days, renewed 30 days before),
    // produce a new certificate.
    let renamed = load(
        &generated(&["localhost", "nas.home.arpa"]),
        state.path(),
        NOW_MS,
    )
    .unwrap();
    assert!(matches!(
        renamed.origin,
        CertOrigin::Generated { created: true, .. }
    ));
    assert_ne!(renamed.fingerprint, first.fingerprint);
    let names = generated(&["localhost", "nas.home.arpa"]);
    let kept = load(&names, state.path(), NOW_MS + 690 * DAY_MS).unwrap();
    assert_eq!(kept.fingerprint, renamed.fingerprint);
    let renewed = load(&names, state.path(), NOW_MS + 701 * DAY_MS).unwrap();
    assert_ne!(renewed.fingerprint, renamed.fingerprint);

    // A damaged pair (as after a crash mid-replacement) is regenerated.
    std::fs::write(state.path().join("tls/self-signed.crt.pem"), "garbage").unwrap();
    let repaired = load(&names, state.path(), NOW_MS + 701 * DAY_MS).unwrap();
    assert!(matches!(
        repaired.origin,
        CertOrigin::Generated { created: true, .. }
    ));

    // A key readable by others is refused, not silently replaced.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key = state.path().join("tls/self-signed.key.pem");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            load(&names, state.path(), NOW_MS + 701 * DAY_MS),
            Err(TlsError::Permissions(_))
        ));
    }

    assert!(matches!(
        load(&generated(&["bad name"]), state.path(), NOW_MS),
        Err(TlsError::BadName(_))
    ));
}

#[test]
fn owner_pem_files_are_used_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let make = || {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        (cert, key)
    };
    let (cert, key) = make();
    let (_, other_key) = make();
    let write = |name: &str, contents: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path
    };
    let cert_file = write("cert.pem", cert.pem().as_bytes());
    let key_file = write("key.pem", key.serialize_pem().as_bytes());
    let loaded = load(
        &TlsSource::Files {
            cert: cert_file.clone(),
            key: key_file.clone(),
        },
        dir.path(),
        NOW_MS,
    )
    .unwrap();
    assert_eq!(loaded.origin, CertOrigin::Files);
    assert_eq!(
        loaded.fingerprint,
        cloude_pool::http::tls::fingerprint(cert.der())
    );
    assert!(!dir.path().join("tls").exists(), "nothing generated");

    let files = |cert, key| TlsSource::Files { cert, key };
    let mismatched = write("other.pem", other_key.serialize_pem().as_bytes());
    assert!(matches!(
        load(&files(cert_file.clone(), mismatched), dir.path(), NOW_MS),
        Err(TlsError::Rustls(_))
    ));
    let empty = write("empty.pem", b"");
    assert!(matches!(
        load(&files(empty.clone(), key_file.clone()), dir.path(), NOW_MS),
        Err(TlsError::NoCertificate(_))
    ));
    let err = load(&files(cert_file.clone(), empty), dir.path(), NOW_MS).unwrap_err();
    assert!(matches!(err, TlsError::NoKey { .. }), "{err}");
    let big = write("big.pem", &vec![b'a'; 1024 * 1024 + 1]);
    assert!(matches!(
        load(&files(big, key_file.clone()), dir.path(), NOW_MS),
        Err(TlsError::TooLarge(_))
    ));
    let missing = dir.path().join("missing.pem");
    assert!(matches!(
        load(&files(missing, key_file), dir.path(), NOW_MS),
        Err(TlsError::Io { .. })
    ));
    // Errors never print key material.
    let secret_line = key.serialize_pem().lines().nth(1).unwrap().to_owned();
    assert!(!format!("{err} {err:?}").contains(&secret_line));
}

// ---------------------------------------------------------------- serving

struct Server {
    addr: SocketAddr,
    roots: rustls::RootCertStore,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
    _t: TestPool,
}

impl Server {
    async fn start(limits: Limits) -> Self {
        Self::start_with(limits, LoginLimits::default()).await
    }

    async fn start_with(limits: Limits, login: LoginLimits) -> Self {
        let t = TestPool::new().await;
        let clock = Arc::new(SystemWallClock) as Arc<dyn WallClock>;
        let auth = Auth::new(&t.store, Arc::clone(&clock), AuthPolicy::default()).unwrap();
        auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
            .await
            .unwrap();
        let LoadedTls { config, .. } = load(
            &generated(&["localhost", "127.0.0.1"]),
            t.dir.path(),
            clock.unix_ms().unwrap(),
        )
        .unwrap();
        let roots = trust(&cert_path(t.dir.path()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let limiter = LoginLimiter::new(login, Arc::new(SystemClock::new()));
        let app = cloude_pool::http::router(
            auth,
            clock,
            limiter,
            cloude_pool::http::AccountAdmin::new(
                &t.store,
                cloude_pool::plugins::PluginSet::builtin(),
            ),
            None,
            None,
        );
        let task = tokio::spawn(serve(listener, config, app, limits, async {
            let _ = stopped.await;
        }));
        Self {
            addr,
            roots,
            stop: Some(stop),
            task,
            _t: t,
        }
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        // Well under the 10 s drain timeout: open connections are asked to
        // close, not waited out.
        tokio::time::timeout(Duration::from_secs(5), &mut self.task)
            .await
            .expect("server drains")
            .unwrap();
    }
}

#[tokio::test]
async fn serves_https_only_with_the_trusted_certificate() {
    let server = Server::start(Limits::default()).await;
    let reply = https_get(server.addr, server.roots.clone(), "/login", None)
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.alpn.as_deref(), Some(&b"http/1.1"[..]));
    // The hybrid post-quantum key exchange is preferred.
    assert_eq!(reply.key_exchange.as_deref(), Some("X25519MLKEM768"));
    assert!(reply.headers.contains_key("strict-transport-security"));

    // The whole browser flow over TLS: login, cookie, admin page.
    let reply = https_post_form(
        server.addr,
        server.roots.clone(),
        "/login",
        format!("username={USER}&password=correct+horse+battery+staple"),
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 303, "{}", reply.body);
    let cookie = reply.headers["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let reply = https_get(server.addr, server.roots.clone(), "/admin/", Some(&cookie))
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains(USER));

    // A client that does not trust the certificate gets no connection.
    let untrusting = https_get(server.addr, rustls::RootCertStore::empty(), "/login", None).await;
    assert!(untrusting.is_err());

    // Cleartext HTTP to the TLS port gets no HTTP response.
    let mut plain = TcpStream::connect(server.addr).await.unwrap();
    plain
        .write_all(b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buffer = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), plain.read_to_end(&mut buffer)).await;
    assert!(
        !buffer.starts_with(b"HTTP/"),
        "{:?}",
        String::from_utf8_lossy(&buffer)
    );

    server.stop().await;
}

#[tokio::test]
async fn connections_beyond_the_bound_wait_and_shutdown_drains() {
    let server = Server::start(Limits {
        max_connections: 1,
        handshake_timeout: Duration::from_secs(30),
        ..Limits::default()
    })
    .await;
    // One idle connection holds the only slot (in its TLS handshake).
    let idle = TcpStream::connect(server.addr).await.unwrap();
    let waiting = tokio::spawn(https_get(server.addr, server.roots.clone(), "/login", None));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "a second connection was served");
    drop(idle);
    let reply = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("served once the slot is free")
        .unwrap()
        .unwrap();
    assert_eq!(reply.status, 200);

    // Shutdown finishes although a client still holds a connection kept
    // alive after a request (it holds the only slot; a second client waits
    // in the backlog).
    let tcp = TcpStream::connect(server.addr).await.unwrap();
    let mut kept = bytes_body::connector(server.roots.clone())
        .connect(
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .unwrap();
    kept.write_all(b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buffer = [0u8; 16];
    kept.read_exact(&mut buffer).await.unwrap();
    assert_eq!(&buffer[..12], b"HTTP/1.1 200");
    let _waiting = TcpStream::connect(server.addr).await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn login_limits_see_the_connections_peer_address() {
    // Loopback skips the global bucket; a request without its peer address
    // would count as the unknown source, which does not.
    let server = Server::start_with(
        Limits::default(),
        LoginLimits {
            source_burst: 2,
            source_interval: Duration::from_secs(3600),
            global_burst: 1,
            global_interval: Duration::from_secs(3600),
            max_sources: 16,
        },
    )
    .await;
    let wrong = format!("username={USER}&password=wrong+password");
    for _ in 0..2 {
        let reply = https_post_form(server.addr, server.roots.clone(), "/login", wrong.clone())
            .await
            .unwrap();
        assert_eq!(reply.status, 401);
    }
    let right = format!("username={USER}&password={}", PASSWORD.replace(' ', "+"));
    let reply = https_post_form(server.addr, server.roots.clone(), "/login", right)
        .await
        .unwrap();
    assert_eq!(reply.status, 429);
    assert_eq!(reply.headers["retry-after"], "3600");
    server.stop().await;
}

#[tokio::test]
async fn slow_and_idle_clients_are_disconnected() {
    let server = Server::start(Limits {
        handshake_timeout: Duration::from_millis(500),
        header_timeout: Duration::from_millis(500),
        ..Limits::default()
    })
    .await;
    // No TLS handshake at all.
    let mut silent = TcpStream::connect(server.addr).await.unwrap();
    let mut buffer = [0u8; 64];
    let closed = tokio::time::timeout(Duration::from_secs(5), silent.read(&mut buffer)).await;
    assert!(matches!(closed, Ok(Ok(0) | Err(_))), "handshake deadline");

    // A handshake, then no request headers.
    let tcp = TcpStream::connect(server.addr).await.unwrap();
    let mut tls = bytes_body::connector(server.roots.clone())
        .connect(
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), tls.read(&mut buffer)).await;
    assert!(matches!(closed, Ok(Ok(0) | Err(_))), "header deadline");

    // A kept-alive connection idle after its first request.
    let tcp = TcpStream::connect(server.addr).await.unwrap();
    let mut tls = bytes_body::connector(server.roots.clone())
        .connect(
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .unwrap();
    tls.write_all(b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let drained = tokio::time::timeout(Duration::from_secs(5), async {
        let mut received = Vec::new();
        loop {
            match tls.read(&mut buffer).await {
                Ok(0) | Err(_) => break received,
                Ok(n) => received.extend_from_slice(&buffer[..n]),
            }
        }
    })
    .await
    .expect("idle keep-alive connection closed");
    assert!(drained.starts_with(b"HTTP/1.1 200"));
    server.stop().await;
}

// ---------------------------------------------------------------- binary

fn run_bin(args: &[&std::ffi::OsStr], stdin: &str) -> std::process::Output {
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[tokio::test]
async fn the_binary_serves_https_after_the_owner_exists() {
    let state = tempfile::tempdir().unwrap();
    let s = state.path().as_os_str();
    let serve_args: [&std::ffi::OsStr; 5] = [
        "serve".as_ref(),
        "--state-dir".as_ref(),
        s,
        "--listen".as_ref(),
        "127.0.0.1:0".as_ref(),
    ];
    let out = run_bin(&serve_args, "");
    assert!(!out.status.success(), "served without an owner");
    assert!(String::from_utf8_lossy(&out.stderr).contains("init-owner"));

    let init: [&std::ffi::OsStr; 5] = [
        "init-owner".as_ref(),
        "--state-dir".as_ref(),
        s,
        "--username".as_ref(),
        USER.as_ref(),
    ];
    let out = run_bin(&init, &format!("{PASSWORD}\n{PASSWORD}\n"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .args(serve_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let lines = tokio::task::spawn_blocking(move || {
        let mut lines = Vec::new();
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            let done = line.starts_with("listening on ");
            lines.push(line);
            if done {
                break;
            }
        }
        lines
    });
    let lines = tokio::time::timeout(Duration::from_secs(60), lines)
        .await
        .expect("server started")
        .unwrap();
    let result = async {
        let listening = lines.last().unwrap();
        let addr: SocketAddr = listening
            .strip_prefix("listening on https://")
            .and_then(|rest| rest.strip_suffix('/'))
            .unwrap()
            .parse()
            .unwrap();
        assert!(addr.ip().is_loopback());
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("certificate: new self-signed")),
            "{lines:?}"
        );
        let fingerprint = lines
            .iter()
            .find_map(|l| l.strip_prefix("certificate SHA-256: "))
            .unwrap();
        let pem = CertificateDer::from_pem_file(cert_path(state.path())).unwrap();
        assert_eq!(fingerprint, cloude_pool::http::tls::fingerprint(&pem));
        let reply = https_get(addr, trust(&cert_path(state.path())), "/login", None)
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        let reply = https_get(addr, trust(&cert_path(state.path())), "/dav/", None)
            .await
            .unwrap();
        assert_eq!(reply.status, 401);
    }
    .await;
    child.kill().unwrap();
    let _ = child.wait();
    result
}

/// A supervisor may close the pipes it started the server with.
#[cfg(unix)]
#[tokio::test]
async fn the_server_outlives_its_closed_output_pipes() {
    let state = tempfile::tempdir().unwrap();
    let s = state.path().as_os_str();
    let init = ["init-owner".as_ref(), "--state-dir".as_ref(), s];
    let init = [&init[..], &["--username".as_ref(), USER.as_ref()]].concat();
    let out = run_bin(&init, &format!("{PASSWORD}\n{PASSWORD}\n"));
    assert!(out.status.success());
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .args(["serve".as_ref(), "--state-dir".as_ref(), s])
        .args(["--listen", "127.0.0.1:0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let addr: SocketAddr = lines
        .find_map(|line| {
            let line = line.unwrap();
            let rest = line.strip_prefix("listening on https://")?;
            Some(rest.trim_end_matches('/').parse().unwrap())
        })
        .unwrap();
    drop(lines);
    let reply = https_get(addr, trust(&cert_path(state.path())), "/login", None)
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    let kill = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    // It prints `stopped` on the way out.
    let status = tokio::task::spawn_blocking(move || child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "{status}");
}

/// Everything the `serve` process writes while it handles logins, devices,
/// DAV requests, refusals, and shutdown, checked for every secret it saw;
/// and every file it leaves: the metadata with the audit log, and a backup.
#[tokio::test]
async fn the_log_the_state_and_the_backups_contain_no_secrets() {
    use base64::Engine;
    let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);

    let state = tempfile::tempdir().unwrap();
    let s = state.path().as_os_str();
    let init: [&std::ffi::OsStr; 5] = [
        "init-owner".as_ref(),
        "--state-dir".as_ref(),
        s,
        "--username".as_ref(),
        USER.as_ref(),
    ];
    let out = run_bin(&init, &format!("{PASSWORD}\n{PASSWORD}\n"));
    assert!(out.status.success());
    let mut log = String::from_utf8_lossy(&out.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    // It shows the recovery key, once; nothing else ever does.
    let out = run_bin(&["init-keys".as_ref(), "--state-dir".as_ref(), s], "");
    assert!(out.status.success());
    let shown = String::from_utf8_lossy(&out.stdout).into_owned();
    let recovery = shown
        .split_whitespace()
        .find(|word| cloude_pool::keys::RecoveryKey::parse(word).is_ok())
        .expect("a recovery key")
        .to_owned();
    let backup_dir = tempfile::tempdir().unwrap();
    let local_dir = backup_dir.path().to_str().unwrap().to_owned();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .args(["serve".as_ref(), "--state-dir".as_ref(), s])
        .args(["--listen", "127.0.0.1:0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The reader keeps every stdout line for the check and reports the
    // listening address as soon as it appears.
    let (addr_tx, addr_rx) = std::sync::mpsc::channel::<SocketAddr>();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut all = String::new();
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(rest) = line.strip_prefix("listening on https://") {
                let _ = addr_tx.send(rest.trim_end_matches('/').parse().unwrap());
            }
            all.push_str(&line);
            all.push('\n');
        }
        all
    });
    let addr = tokio::task::spawn_blocking(move || addr_rx.recv_timeout(Duration::from_secs(60)))
        .await
        .unwrap()
        .expect("server started");
    let roots = trust(&cert_path(state.path()));
    let form = "application/x-www-form-urlencoded";
    let wrong_password = "wrong horse battery staple 42";
    let login_body = |password: &str| {
        serde_urlencoded::to_string([("username", USER), ("password", password)]).unwrap()
    };

    let scenario = tokio::spawn(async move {
        let mut secrets: Vec<String> = vec![PASSWORD.into(), wrong_password.into()];
        let reply = https(
            addr,
            roots.clone(),
            "POST",
            "/login",
            &[("content-type", form)],
            login_body(wrong_password),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 401);
        let reply = https(
            addr,
            roots.clone(),
            "POST",
            "/login",
            &[("content-type", form)],
            login_body(PASSWORD),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 303);
        let cookie = reply.headers["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let token = cookie.split_once('=').unwrap().1.to_owned();
        let csrf = cloude_pool::auth::SessionToken::parse(&token)
            .unwrap()
            .csrf_token();
        secrets.extend([token.clone(), csrf.clone()]);

        let body = serde_urlencoded::to_string([
            ("label", "laptop"),
            ("capability", "read-write"),
            ("expires_days", ""),
            ("csrf", csrf.as_str()),
        ])
        .unwrap();
        let reply = https(
            addr,
            roots.clone(),
            "POST",
            "/admin/devices",
            &[("content-type", form), ("cookie", &cookie)],
            body,
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 200, "{}", reply.body);
        let start = reply.body.find("cpd-").unwrap();
        let app_password = reply.body[start..].split('<').next().unwrap().to_owned();
        let device_secret = app_password.rsplit('-').next().unwrap().to_owned();
        assert_eq!(device_secret.len(), 64);
        let mut forged = app_password.clone();
        forged.replace_range(
            forged.len() - 1..,
            if forged.ends_with('0') { "1" } else { "0" },
        );
        secrets.extend([
            app_password.clone(),
            device_secret,
            forged.clone(),
            b64(&format!("{USER}:{app_password}")),
            b64(&format!("{USER}:{forged}")),
            b64(&format!("{USER}:{PASSWORD}")),
        ]);

        // DAV: the right device, a forged one, the owner password over Basic,
        // malformed and ambiguous credentials, and the cookie without CSRF.
        let ok = format!("Basic {}", b64(&format!("{USER}:{app_password}")));
        let reply = https(
            addr,
            roots.clone(),
            "PUT",
            "/dav/x",
            &[("authorization", &ok)],
            "data".into(),
        )
        .await
        .unwrap();
        // Nowhere to store it: no host is a target.
        assert_eq!(reply.status, 507, "{}", reply.body);
        for (path, fields) in [
            (
                "/admin/backups/settings",
                vec![
                    ("local_dir", local_dir.as_str()),
                    ("keep_last", "2"),
                    ("interval", "off"),
                ],
            ),
            ("/admin/backups/run", vec![]),
        ] {
            let mut fields = fields;
            fields.push(("csrf", csrf.as_str()));
            let reply = https(
                addr,
                roots.clone(),
                "POST",
                path,
                &[("content-type", form), ("cookie", &cookie)],
                serde_urlencoded::to_string(fields).unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(reply.status, 303, "{path}: {}", reply.body);
        }
        for (authorization, status) in [
            (format!("Basic {}", b64(&format!("{USER}:{forged}"))), 401),
            (format!("Basic {}", b64(&format!("{USER}:{PASSWORD}"))), 401),
            (
                format!("Basic {}!", b64(&format!("{USER}:{app_password}"))),
                401,
            ),
        ] {
            let reply = https(
                addr,
                roots.clone(),
                "PROPFIND",
                "/dav/",
                &[("authorization", &authorization)],
                String::new(),
            )
            .await
            .unwrap();
            assert_eq!(reply.status, status);
        }
        let reply = https(
            addr,
            roots.clone(),
            "GET",
            "/dav/",
            &[("authorization", &ok), ("cookie", &cookie)],
            String::new(),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 400);
        let reply = https(
            addr,
            roots.clone(),
            "DELETE",
            "/dav/x",
            &[("cookie", &cookie)],
            String::new(),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 403);
        // A stale session cookie and a device on an admin route.
        let stale = format!("{}={}", cookie.split('=').next().unwrap(), "ab".repeat(32));
        let reply = https(
            addr,
            roots.clone(),
            "GET",
            "/admin/",
            &[("cookie", &stale)],
            String::new(),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 303);
        let reply = https(
            addr,
            roots.clone(),
            "GET",
            "/admin/",
            &[("authorization", &ok)],
            String::new(),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 403);

        // Wrong logins until the rate limit answers.
        let mut limited = false;
        for _ in 0..20 {
            let reply = https(
                addr,
                roots.clone(),
                "POST",
                "/login",
                &[("content-type", form)],
                login_body(wrong_password),
            )
            .await
            .unwrap();
            if reply.status == 429 {
                limited = true;
                break;
            }
            assert_eq!(reply.status, 401);
        }
        assert!(limited, "the login limit never answered");

        let reply = https(
            addr,
            roots.clone(),
            "POST",
            "/logout",
            &[("content-type", form), ("cookie", &cookie)],
            format!("csrf={csrf}"),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 303);
        secrets
    })
    .await;
    // Shut down as an operator would, so the shutdown path writes its part.
    #[cfg(unix)]
    {
        let status = std::process::Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }
    #[cfg(not(unix))]
    child.kill().unwrap();
    let output = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    log.push_str(&reader.join().unwrap());
    // Only now, with the server gone, report a failed scenario.
    let mut secrets = scenario.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
    // Only SIGTERM (Unix) shuts down gracefully; Windows kills the process,
    // which then prints nothing more.
    assert!(
        log.contains("listening on https://") && (!cfg!(unix) || log.contains("stopped")),
        "{log}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    // Normal operation, refusals included, writes nothing to stderr at all.
    assert_eq!(stderr, "", "unexpected server errors");
    log.push_str(&stderr);

    // Password reset prints a summary, never the passwords.
    let reset: [&std::ffi::OsStr; 3] = ["reset-password".as_ref(), "--state-dir".as_ref(), s];
    let new_password = "a completely new owner password";
    let out = run_bin(&reset, &format!("{new_password}\n{new_password}\n"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    log.push_str(&String::from_utf8_lossy(&out.stdout));
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    secrets.push(new_password.into());

    secrets.push(recovery);

    assert_eq!(secrets.len(), 12);
    let mut files = Vec::new();
    let mut folders = vec![state.path().to_owned(), backup_dir.path().to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                files.push((std::fs::read(&path).unwrap(), path));
            }
        }
    }
    let holds = |text: &str| {
        let holding = files
            .iter()
            .filter(|(bytes, _)| bytes.windows(text.len()).any(|w| w == text.as_bytes()));
        holding.map(|(_, path)| path).collect::<Vec<_>>()
    };
    assert!(
        !holds("laptop").is_empty(),
        "the search finds what is there"
    );
    assert!(
        files.iter().any(|(_, p)| p.starts_with(backup_dir.path())),
        "no backup was made"
    );
    for secret in &secrets {
        assert!(!secret.is_empty());
        assert!(
            !log.contains(secret.as_str()),
            "the log contains a secret:\n{log}"
        );
        let holding = holds(secret);
        assert!(holding.is_empty(), "a secret is in {holding:?}");
    }
}

/// A checkpoint taken at schema version 7 is restored by this binary, which
/// migrates it, and then served: its file reads back through `/dav`.
#[tokio::test]
async fn a_checkpoint_from_before_migration_0008_restores_and_serves() {
    use cloude_pool::auth::Capability;
    use cloude_pool::backup::{BackupOptions, Backups};
    use cloude_pool::hosts::{Backend, LocalDiskConfig, Registry};
    use cloude_pool::keys::Keyring;
    use cloude_pool::namespace::CommitPrecondition;
    use cloude_pool::storage::placement::CapacityLedger;
    use cloude_pool::storage::pool::{BackendSet, Pool, PoolOptions};
    use common::schema::{downgrade_to_0007, recorded_version};

    let content = "written before migration 0008\n";
    let clock = || Arc::new(SystemWallClock) as Arc<dyn WallClock>;
    let roots = tempfile::tempdir().unwrap();
    let checkpoints = tempfile::tempdir().unwrap();
    let t = TestPool::new().await;
    let db = common::metadata_path(t.dir.path());
    Auth::new(&t.store, clock(), AuthPolicy::default())
        .unwrap()
        .create_owner(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    let (keys, recovery) = Keyring::new(&t.store).initialize().await.unwrap();
    let registry = Registry::new(&t.store);
    let host = common::target_host(&t.store, "h").await;
    for i in 0..5 {
        let root = roots.path().join(format!("a{i}"));
        std::fs::create_dir(&root).unwrap();
        let mut config = LocalDiskConfig::new(root);
        config.quota_bytes = Some(1 << 30);
        config.max_objects = Some(1000);
        config.max_object_bytes = Some(1 << 28);
        let account = registry
            .add_localdisk_account(host.id, &format!("a{i}"), config)
            .await
            .unwrap();
        let disk = registry.open_localdisk(&account).await.unwrap();
        let quota = disk.quota().await.unwrap();
        CapacityLedger::new(&t.store)
            .record(account.id, &quota, &disk.capabilities())
            .await
            .unwrap();
    }
    {
        let set = BackendSet::open_localdisk(&registry).await.unwrap();
        let (pool, _) = Pool::open(&t.store, keys.clone(), set.clone(), PoolOptions::default())
            .await
            .unwrap();
        let version = pool
            .write(&[host.id], content.len() as u64, &mut content.as_bytes())
            .await
            .unwrap()
            .version;
        pool.commit(version, &common::p("/kept.txt"), CommitPrecondition::Any)
            .await
            .unwrap();
        let (backups, _) = Backups::open(&t.store, keys, set, BackupOptions::default())
            .await
            .unwrap();
        backups
            .set_local_dir(Some(checkpoints.path()))
            .await
            .unwrap();
        // From here the live database, and so the checkpoint, is version 7.
        downgrade_to_0007(&db).await;
        backups.backup_now().await.unwrap();
    }
    let raw = common::raw_pool(&db).await;
    assert_eq!(recorded_version(&raw).await, 7);
    raw.close().await;
    t.store.close().await;

    let state = tempfile::tempdir().unwrap();
    let s = state.path().as_os_str();
    let out = run_bin(
        &[
            "restore".as_ref(),
            "--state-dir".as_ref(),
            s,
            "--from".as_ref(),
            checkpoints.path().as_os_str(),
        ],
        &format!("{}\n", recovery.to_text().as_str()),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A restore revokes every credential, so the mount needs a new one.
    let (store, _) = common::open_at(state.path()).await;
    assert_eq!(
        store.schema_version().await.unwrap(),
        common::schema::LATEST
    );
    let device = Auth::new(&store, clock(), AuthPolicy::default())
        .unwrap()
        .create_device("mount", Capability::ReadOnly, None)
        .await
        .unwrap();
    store.close().await;

    let server = ServeChild::start(state.path()).await;
    // The backup service (M4-4) and the mirror jobs (M5-2) open beside
    // the pool.
    for service in ["area=backup msg=\"opened", "area=mirrors msg=\"opened\""] {
        let opened = server.lines.iter().any(|l| l.contains(service));
        assert!(opened, "{service}: {:?}", server.lines);
    }
    let reply = server
        .dav("GET", "/dav/kept.txt", &device.password.to_text(), "")
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, content);
}

/// `serve` as a child process, killed when the test ends.
struct ServeChild {
    child: std::process::Child,
    addr: SocketAddr,
    roots: rustls::RootCertStore,
    /// What it printed up to the listening address.
    lines: Vec<String>,
}

impl Drop for ServeChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl ServeChild {
    async fn start(state: &Path) -> Self {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
            .args(["serve".as_ref(), "--state-dir".as_ref(), state.as_os_str()])
            .args(["--listen", "127.0.0.1:0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let read = tokio::task::spawn_blocking(move || {
            let mut lines = Vec::new();
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let address = line
                    .strip_prefix("listening on https://")
                    .map(|rest| rest.trim_end_matches('/').parse().unwrap());
                lines.push(line);
                if address.is_some() {
                    return (address, lines);
                }
            }
            (None, lines)
        });
        // A child that fails ends its output, so this does not wait for it.
        let (addr, lines) = read.await.unwrap();
        let Some(addr) = addr else {
            let _ = child.kill();
            panic!("the server did not start: {lines:?}");
        };
        Self {
            child,
            addr,
            roots: trust(&cert_path(state)),
            lines,
        }
    }

    async fn dav(&self, method: &str, path: &str, password: &str, body: &str) -> bytes_body::Reply {
        use base64::Engine;
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{password}"));
        let basic = format!("Basic {basic}");
        let headers = [("authorization", basic.as_str())];
        let request = https(
            self.addr,
            self.roots.clone(),
            method,
            path,
            &headers,
            body.to_owned(),
        );
        tokio::time::timeout(Duration::from_secs(60), request)
            .await
            .expect("a reply in time")
            .unwrap()
    }
}

/// One account's folder is gone and another host's plugin is not in this
/// binary: `serve` starts, names both, and works with what is left.
#[tokio::test]
async fn the_binary_serves_with_unavailable_accounts_and_names_them() {
    use cloude_pool::auth::Capability;
    use cloude_pool::hosts::{LocalDiskConfig, Registry};
    use cloude_pool::keys::Keyring;
    use cloude_pool::namespace::CommitPrecondition;
    use cloude_pool::plugins::{AccountConfig, PluginSet};
    use cloude_pool::storage::placement::CapacityLedger;
    use cloude_pool::storage::pool::{BackendSet, Pool, PoolOptions};
    use common::plugin::FOLDER;

    let roots = tempfile::tempdir().unwrap();
    let t = TestPool::new().await;
    let clock = Arc::new(SystemWallClock) as Arc<dyn WallClock>;
    let auth = Auth::new(&t.store, clock, AuthPolicy::default()).unwrap();
    auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    let device = auth
        .create_device("mount", Capability::ReadWrite, None)
        .await
        .unwrap();
    let password = device.password.to_text();
    let (keys, _) = Keyring::new(&t.store).initialize().await.unwrap();
    let registry = Registry::new(&t.store);
    let disks = common::target_host(&t.store, "disks").await.id;
    let folders = common::target_host(&t.store, "folders").await.id;
    let mut accounts = Vec::new();
    for i in 0..5 {
        let disk = roots.path().join(format!("d{i}"));
        let folder = roots.path().join(format!("f{i}"));
        std::fs::create_dir(&disk).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let mut config = LocalDiskConfig::new(disk);
        config.quota_bytes = Some(1 << 30);
        config.max_objects = Some(1000);
        config.max_object_bytes = Some(1 << 28);
        let account = registry
            .add_localdisk_account(disks, &format!("d{i}"), config)
            .await
            .unwrap();
        accounts.push(account.id);
        let config = AccountConfig::new()
            .with("root", folder.to_str().unwrap())
            .with("quota_bytes", (1u64 << 30).to_string())
            .with("max_objects", "1000")
            .with("max_object_bytes", (1u64 << 28).to_string());
        let account = registry
            .add_plugin_account(folders, &format!("f{i}"), &FOLDER, &config)
            .await
            .unwrap();
        accounts.push(account.id);
    }
    let mut plugins = PluginSet::builtin();
    plugins.add(&FOLDER);
    let set = BackendSet::open(&registry, &plugins).await.unwrap();
    for account in accounts {
        let backend = set.get(account).unwrap();
        let quota = backend.quota().await.unwrap();
        CapacityLedger::new(&t.store)
            .record(account, &quota, &backend.capabilities())
            .await
            .unwrap();
    }
    let (pool, _) = Pool::open(&t.store, keys, set, PoolOptions::default())
        .await
        .unwrap();
    for (path, hosts) in [
        ("/both.txt", &[disks, folders][..]),
        ("/folders.txt", &[folders]),
    ] {
        let version = pool
            .write(hosts, path.len() as u64, &mut path.as_bytes())
            .await
            .unwrap()
            .version;
        pool.commit(version, &common::p(path), CommitPrecondition::Any)
            .await
            .unwrap();
    }
    drop((pool, auth));
    let TestPool { dir, store, .. } = t;
    store.close().await;
    std::fs::rename(roots.path().join("d0"), roots.path().join("moved")).unwrap();

    let server = ServeChild::start(dir.path()).await;
    let reported: Vec<String> = server
        .lines
        .iter()
        .filter(|l| l.contains(" is unavailable: "))
        .map(|l| l.replace("\\\"", "\""))
        .collect();
    assert_eq!(reported.len(), 6, "{:?}", server.lines);
    assert!(reported.iter().any(|l| {
        l.contains("msg=\"account \"d0\" of host \"disks\" is unavailable: it could not")
    }));
    for i in 0..5 {
        let line = format!(
            "account \"f{i}\" of host \"folders\" is unavailable: \
             plugin \"test.folder\" is not in this build"
        );
        assert!(reported.iter().any(|l| l.contains(&line)), "{reported:?}");
    }
    let reply = server.dav("GET", "/dav/both.txt", &password, "").await;
    assert_eq!((reply.status.as_u16(), &*reply.body), (200, "/both.txt"));
    // The file exists; its only copy cannot be reached now.
    let reply = server.dav("GET", "/dav/folders.txt", &password, "").await;
    assert_eq!(reply.status, 503);
    let reply = server.dav("PUT", "/dav/new.txt", &password, "new").await;
    assert_eq!(reply.status, 201);
    let reply = server.dav("GET", "/dav/new.txt", &password, "").await;
    assert_eq!((reply.status.as_u16(), &*reply.body), (200, "new"));
}
