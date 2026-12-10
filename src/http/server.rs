//! The TLS accept loop: bounded connections, handshake, header, and
//! stalled-write deadlines, HTTP/1.1, and a graceful drain on shutdown.
//!
//! When `max_connections` are open the loop stops accepting, so further
//! clients wait in the kernel backlog instead of consuming memory. Every
//! connection task is tracked; shutdown stops accepting, asks open
//! connections to finish their current request, and aborts the rest after
//! `drain_timeout`. Aborting a connection cancels its request, which is
//! never a commit (handlers commit in single transactions).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::Request;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

use super::ClientAddr;
use super::stall::StallGuard;

/// Resource bounds of the listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Open connections at once, including TLS handshakes.
    pub max_connections: usize,
    /// A TLS handshake must finish within this time.
    pub handshake_timeout: Duration,
    /// Request headers (also of the next request on a kept-alive
    /// connection) must arrive within this time.
    pub header_timeout: Duration,
    /// Shutdown waits this long for open requests before aborting them.
    pub drain_timeout: Duration,
    /// A write the client does not read for this long ends the connection
    /// (stall.rs): a download whose client stopped reading frees its
    /// connection and its read slot.
    pub write_stall: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 256,
            handshake_timeout: Duration::from_secs(10),
            header_timeout: Duration::from_secs(30),
            drain_timeout: Duration::from_secs(10),
            write_stall: Duration::from_secs(120),
        }
    }
}

const MAX_HEADERS: usize = 64;
const MAX_READ_BUFFER: usize = 64 * 1024;

/// Serves `app` over TLS on `listener` until `shutdown` completes, then
/// drains. Returns after every connection task has ended.
pub async fn serve(
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    app: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
) {
    let acceptor = TlsAcceptor::from(tls);
    let permits = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    let (stop, stopped) = watch::channel(false);
    let mut connections = JoinSet::new();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let permit = tokio::select! {
            biased;
            () = &mut shutdown => break,
            permit = Arc::clone(&permits).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };
        let accepted = tokio::select! {
            biased;
            () = &mut shutdown => break,
            accepted = listener.accept() => accepted,
        };
        while connections.try_join_next().is_some() {}
        match accepted {
            Ok((stream, peer)) => {
                connections.spawn(connection(
                    stream,
                    peer,
                    acceptor.clone(),
                    app.clone(),
                    limits,
                    stopped.clone(),
                    permit,
                ));
            }
            Err(error) => {
                // Typically out of file descriptors: back off briefly.
                eprintln!("error: accepting a connection: {error}");
                tokio::select! {
                    biased;
                    () = &mut shutdown => break,
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        }
    }
    drop(listener);
    let _ = stop.send(true);
    let drained = tokio::time::timeout(limits.drain_timeout, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }
}

async fn connection(
    stream: TcpStream,
    peer: std::net::SocketAddr,
    acceptor: TlsAcceptor,
    app: Router,
    limits: Limits,
    mut stopped: watch::Receiver<bool>,
    _permit: OwnedSemaphorePermit,
) {
    let _ = stream.set_nodelay(true);
    let stream = StallGuard::new(stream, limits.write_stall);
    let tls = tokio::select! {
        biased;
        _ = stopped.wait_for(|stop| *stop) => return,
        handshake = tokio::time::timeout(limits.handshake_timeout, acceptor.accept(stream)) => {
            match handshake {
                Ok(Ok(tls)) => tls,
                // Failed or slow handshakes are the client's problem; not logged
                // per connection so scanners cannot flood the log.
                _ => return,
            }
        }
    };
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_timeout)
        .max_headers(MAX_HEADERS)
        .max_buf_size(MAX_READ_BUFFER)
        .keep_alive(true);
    // Every request learns the connection's peer address (login limits);
    // forwarded headers are never trusted for it.
    let app = app.map_request(move |mut request: Request<hyper::body::Incoming>| {
        request.extensions_mut().insert(ClientAddr(peer));
        request
    });
    let connection = builder.serve_connection(TokioIo::new(tls), TowerToHyperService::new(app));
    let mut connection = std::pin::pin!(connection);
    tokio::select! {
        _ = connection.as_mut() => return,
        _ = stopped.wait_for(|stop| *stop) => {}
    }
    connection.as_mut().graceful_shutdown();
    let _ = connection.await;
}
