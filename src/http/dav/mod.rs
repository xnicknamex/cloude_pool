//! The WebDAV handler (M3-3, ADR 0011 section 3): an own handler over the
//! namespace and the content pool, behind the `/dav` authentication guard.
//!
//! Every method maps onto the shared services: reads pin a committed
//! version; PUT streams through [`Pool::write`] and publishes with
//! [`Pool::commit_as`]; MKCOL, DELETE, MOVE, and LOCK use the fenced,
//! lock-checked namespace operations; COPY uses [`Pool::copy`]. Nothing is
//! acknowledged before its commit, and a failed write leaves the previous
//! version current (DAV-1). Class 1 and 2: exclusive write locks only.

mod body;
mod failed;
pub(crate) mod href;
mod ifheader;
mod xml;

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use futures_util::stream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use self::body::{BodyReader, ReadStream, Revocation};
pub use self::failed::{FAILED_UPLOAD_WINDOW, MAX_FAILED_UPLOADS};
use self::failed::{FailedUploads, PutAttempt};
use self::href::{HrefError, href};
use self::ifheader::{ConditionKind, List};
use self::xml::{Multistatus, PropFind, PropName, XmlError};
use super::{internal_error, linger, plain};
use crate::auth::Grant;
use crate::clock::WallClock;
use crate::hosts::{HostId, Registry};
use crate::metadata::{FenceRejected, MetadataStore};
use crate::namespace::{
    Actor, CommitPrecondition, ETag, LockDepth, LockHolder, LockInfo, LockRequest, LockToken,
    MoveMode, Namespace, NamespaceError, NamespacePath, Node, NodeKind, NodePin,
};
use crate::storage::format::FormatError;
use crate::storage::pool::{CopyDepth, Pool, PoolError};

/// Largest XML request body (PROPFIND, PROPPATCH, LOCK).
pub const XML_BODY_LIMIT: usize = 64 * 1024;
/// Entries per listing page of a depth-1 PROPFIND; the reply is streamed
/// page by page.
const LIST_PAGE: u32 = 500;
/// A page holds fewer entries when the property names a client asked for
/// would take more than this in it.
const PAGE_ECHO_BYTES: usize = 1024 * 1024;
/// Suggested wait after a temporary unavailability.
const RETRY_AFTER_SECS: &str = "30";
/// `Retry-After` when every download slot stayed busy.
const BUSY_RETRY_AFTER_SECS: &str = "5";

const ALLOW: &str =
    "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK";
const XML_TYPE: &str = "application/xml; charset=utf-8";

/// Tunables of the WebDAV handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavOptions {
    /// GET bodies streamed at once; further GETs wait. Each read holds
    /// about `(read_ahead + 2)` windows plus k rows per source (ADR 0011
    /// section 1), about 5.3 MiB at the defaults.
    pub max_concurrent_reads: usize,
    /// The longest a GET waits for one of those reads; then 503 with
    /// `Retry-After`.
    pub read_permit_wait: Duration,
    /// PUTs and COPYs at once; further ones wait. Each write stages up to
    /// k+m shard objects of one stripe, about 160 MiB at the default
    /// profile and stripe size (ADR 0007), and runs its transfers.
    pub max_concurrent_writes: usize,
    /// The longest a PUT or COPY waits for one of those writes; then 503
    /// with `Retry-After`.
    pub write_permit_wait: Duration,
    /// How often a running download checks that its credential was not
    /// revoked; once it was, the download ends.
    pub revocation_check: Duration,
    /// The longest a client may pause sending a request body (PUT, and the
    /// XML bodies of PROPFIND, PROPPATCH, LOCK); then 408 and the
    /// connection is closed. A PUT abandons what it staged.
    pub body_idle: Duration,
}

impl Default for DavOptions {
    fn default() -> Self {
        Self {
            max_concurrent_reads: 16,
            read_permit_wait: Duration::from_secs(30),
            max_concurrent_writes: 16,
            write_permit_wait: Duration::from_secs(30),
            revocation_check: Duration::from_secs(60),
            body_idle: Duration::from_secs(60),
        }
    }
}

/// The WebDAV service: the content pool, a namespace on the same clock, the
/// host registry, and the read bound.
pub struct Dav {
    pool: Arc<Pool>,
    ns: Namespace,
    registry: Registry,
    clock: Arc<dyn WallClock>,
    reads: Arc<Semaphore>,
    read_permit_wait: Duration,
    writes: Arc<Semaphore>,
    write_permit_wait: Duration,
    reader: sqlx::SqlitePool,
    revocation_check: Duration,
    body_idle: Duration,
    failed: Arc<FailedUploads>,
}

impl std::fmt::Debug for Dav {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dav").finish_non_exhaustive()
    }
}

impl Dav {
    /// `pool` must have been opened on `store` with the same `clock`.
    pub fn new(
        store: &MetadataStore,
        pool: impl Into<Arc<Pool>>,
        clock: Arc<dyn WallClock>,
        options: DavOptions,
    ) -> Self {
        Self {
            pool: pool.into(),
            ns: Namespace::with_clock(store, Arc::clone(&clock)),
            registry: Registry::new(store),
            clock,
            reads: Arc::new(Semaphore::new(options.max_concurrent_reads.max(1))),
            read_permit_wait: options.read_permit_wait,
            writes: Arc::new(Semaphore::new(options.max_concurrent_writes.max(1))),
            write_permit_wait: options.write_permit_wait,
            reader: store.reader().clone(),
            revocation_check: options.revocation_check,
            body_idle: options.body_idle,
            failed: Arc::new(FailedUploads::default()),
        }
    }

    /// Abandons, while the server runs, the uploads and copies of handlers
    /// that were dropped before they finished, for example because their
    /// client went away (`Pool::abandon_dropped`). Run it beside the server;
    /// it never ends. Dropping it is safe: the next start abandons what is
    /// left.
    pub fn cleanup(&self) -> impl Future<Output = ()> + Send + 'static {
        let pool = Arc::clone(&self.pool);
        async move {
            loop {
                pool.dropped_handed_over().await;
                if let Err(e) = pool.abandon_dropped().await {
                    super::log_error("abandoning dropped uploads", &e);
                }
            }
        }
    }

    /// Handles one authenticated request.
    pub(crate) async fn handle(self: Arc<Self>, grant: Grant, request: Request) -> Response {
        let path = match href::path_of(request.uri().path()) {
            Ok(path) => path,
            Err(e) => return href_error(&e),
        };
        let lists = match request.headers().get("if") {
            None => Vec::new(),
            Some(value) => match value.to_str().ok().map(ifheader::parse) {
                Some(Ok(lists)) => lists,
                _ => return plain(StatusCode::BAD_REQUEST, "malformed If header"),
            },
        };
        let method = request.method().clone();
        let mut if_pin = None;
        if method != Method::OPTIONS && !lists.is_empty() {
            let host = host_of(&request);
            match self.if_holds(&lists, &path, host.as_deref()).await {
                Ok(IfOutcome::Holds(pin)) => if_pin = pin,
                Ok(IfOutcome::Fails) => return status(StatusCode::PRECONDITION_FAILED),
                Err(response) => return response,
            }
        }
        let tokens = ifheader::submitted_tokens(&lists)
            .iter()
            .filter_map(|t| LockToken::parse(t))
            .collect();
        let actor = grant.actor(tokens);
        let ctx = Ctx {
            dav: &self,
            path,
            grant: &grant,
            actor: &actor,
            holder: grant.lock_holder(),
            if_pin,
        };
        match method.as_str() {
            "OPTIONS" => options(),
            "GET" => ctx.get(request, true).await,
            "HEAD" => ctx.get(request, false).await,
            "PUT" => ctx.put(request).await,
            "DELETE" => ctx.delete(request).await,
            "MKCOL" => ctx.mkcol(request).await,
            "COPY" => ctx.copy_or_move(request, false).await,
            "MOVE" => ctx.copy_or_move(request, true).await,
            "PROPFIND" => ctx.propfind(request).await,
            "PROPPATCH" => ctx.proppatch(request).await,
            "LOCK" => ctx.lock(request, &lists).await,
            "UNLOCK" => ctx.unlock(request).await,
            _ => {
                let mut response = status(StatusCode::METHOD_NOT_ALLOWED);
                response
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static(ALLOW));
                response
            }
        }
    }

    /// Evaluates an `If` header: it holds if any list holds for its
    /// resource (RFC 4918 section 10.4). A list tagged with a resource
    /// outside this server never holds. If the list that holds has an ETag
    /// condition on the request resource, the outcome pins the node it was
    /// evaluated against, for the operation to re-check in its transaction.
    async fn if_holds(
        &self,
        lists: &[List],
        request_path: &NamespacePath,
        host: Option<&str>,
    ) -> Result<IfOutcome, Response> {
        for list in lists {
            let path = match &list.resource {
                None => request_path.clone(),
                Some(tag) => match href::destination(tag, host) {
                    Ok(path) => path,
                    Err(_) => continue,
                },
            };
            let node = match self.ns.stat(&path).await {
                Ok(node) => Some(node),
                Err(NamespaceError::NotFound(_) | NamespaceError::NotADirectory(_)) => None,
                Err(e) => return Err(namespace_error(e, &path)),
            };
            let locks = match &node {
                Some(_) => self
                    .ns
                    .locks_covering(&path)
                    .await
                    .map_err(|e| namespace_error(e, &path))?,
                None => Vec::new(),
            };
            let holds = list.conditions.iter().all(|condition| {
                let matched = match &condition.kind {
                    ConditionKind::Token(token) => locks.iter().any(|l| l.token.as_str() == token),
                    ConditionKind::ETag(tag) => node
                        .as_ref()
                        .and_then(|n| n.etag)
                        .is_some_and(|etag| etag.to_string() == *tag),
                };
                matched != condition.not
            });
            if holds {
                let has_etag = list
                    .conditions
                    .iter()
                    .any(|c| matches!(c.kind, ConditionKind::ETag(_)));
                let pin = if has_etag && path == *request_path {
                    node.as_ref().map(NodePin::of)
                } else {
                    None
                };
                return Ok(IfOutcome::Holds(pin));
            }
        }
        Ok(IfOutcome::Fails)
    }

    /// The hosts a new version at `path` goes to: its mirror targets
    /// (ADR 0013). Hosts that cannot be placed are skipped by the write;
    /// one complete host is still required. A policy change after this
    /// read is reconciled by the mirror jobs (M5-2).
    async fn write_hosts(&self, path: &NamespacePath) -> Result<Vec<HostId>, Response> {
        match self.ns.write_targets(path).await {
            Ok(hosts) => Ok(hosts.into_iter().collect()),
            Err(e) => Err(namespace_error(e, path)),
        }
    }

    /// The namespace both `/dav` and the file browser change.
    pub(crate) fn namespace(&self) -> &Namespace {
        &self.ns
    }

    /// The pool, for the file browser's placement views.
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The pool, shared with the mirror worker.
    pub fn shared_pool(&self) -> Arc<Pool> {
        Arc::clone(&self.pool)
    }

    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    fn now_ms(&self) -> i64 {
        self.clock.unix_ms().unwrap_or(0)
    }
}

/// The result of evaluating an `If` header.
enum IfOutcome {
    Fails,
    /// It holds; with the request resource's node if an ETag condition was
    /// evaluated against it.
    Holds(Option<NodePin>),
}

/// One request's context.
struct Ctx<'a> {
    dav: &'a Arc<Dav>,
    path: NamespacePath,
    grant: &'a Grant,
    actor: &'a Actor<'a>,
    /// The request's credential, as the owner of its locks.
    holder: LockHolder,
    /// The request resource as its `If` header's ETag conditions saw it.
    if_pin: Option<NodePin>,
}

impl Ctx<'_> {
    /// The node at `path`, or `None` if nothing is there, whichever
    /// component is missing.
    async fn stat(&self, path: &NamespacePath) -> Result<Option<Node>, Response> {
        match self.dav.ns.stat(path).await {
            Ok(node) => Ok(Some(node)),
            Err(NamespaceError::NotFound(_) | NamespaceError::NotADirectory(_)) => Ok(None),
            Err(e) => Err(namespace_error(e, path)),
        }
    }

    // ------------------------------------------------------------ GET, HEAD

    async fn get(&self, request: Request, with_body: bool) -> Response {
        let node = match self.stat(&self.path).await {
            Ok(Some(node)) => node,
            Ok(None) => return status(StatusCode::NOT_FOUND),
            Err(response) => return response,
        };
        if node.kind == NodeKind::Directory {
            let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "this is a collection");
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static(ALLOW));
            return response;
        }
        let (Some(version), Some(size), Some(etag)) =
            (node.current_version, node.size_bytes, node.etag)
        else {
            return internal_error("file without a current version", &node.id);
        };
        let headers = request.headers();
        if condition(headers, &header::IF_MATCH, Some(etag)) == Some(false) {
            return status(StatusCode::PRECONDITION_FAILED);
        }
        if condition(headers, &header::IF_NONE_MATCH, Some(etag)) == Some(true) {
            let mut response = status(StatusCode::NOT_MODIFIED);
            set_etag(&mut response, etag);
            return response;
        }
        let range = match requested_range(headers, size, etag) {
            Ok(range) => range,
            Err(()) => {
                let mut response = status(StatusCode::RANGE_NOT_SATISFIABLE);
                insert(
                    &mut response,
                    header::CONTENT_RANGE,
                    &format!("bytes */{size}"),
                );
                return response;
            }
        };
        let partial = range.is_some();
        let range = range.unwrap_or(0..size);
        let length = range.end - range.start;

        let body = if with_body && length > 0 {
            let permit = match slot(
                &self.dav.reads,
                self.dav.read_permit_wait,
                "too many downloads at once",
            )
            .await
            {
                Ok(permit) => permit,
                Err(response) => return response,
            };
            let revocation = Revocation {
                reader: self.dav.reader.clone(),
                grant: self.grant.clone(),
                every: self.dav.revocation_check,
            };
            let mut stream = ReadStream::new(
                Arc::clone(&self.dav.pool),
                version,
                range.clone(),
                permit,
                revocation,
            );
            // The first window is verified before any header is sent, so a
            // version that cannot be read now gets a status, not a cut body.
            match stream.next().await {
                Some(Ok(first)) => {
                    Body::from_stream(stream::once(async { Ok(first) }).chain(stream))
                }
                Some(Err(e)) => {
                    return match stream.take_failure() {
                        Some(failure) => pool_error(failure, &self.path),
                        None => internal_error("reading", &e),
                    };
                }
                None => return internal_error("reading", &"no data for a non-empty range"),
            }
        } else {
            Body::empty()
        };
        let mut response = Response::new(body);
        *response.status_mut() = if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        };
        insert(&mut response, header::CONTENT_LENGTH, &length.to_string());
        if partial {
            insert(
                &mut response,
                header::CONTENT_RANGE,
                &format!("bytes {}-{}/{size}", range.start, range.end - 1),
            );
        }
        insert(
            &mut response,
            header::CONTENT_TYPE,
            "application/octet-stream",
        );
        insert(&mut response, header::ACCEPT_RANGES, "bytes");
        insert(
            &mut response,
            header::LAST_MODIFIED,
            &http_date(node.modified_at_ms),
        );
        set_etag(&mut response, etag);
        response
    }

    // ------------------------------------------------------------ PUT

    /// The live locks, if `want` shows lock discovery; else none.
    async fn locks_for(&self, want: &PropFind) -> Result<Vec<LockInfo>, NamespaceError> {
        self.dav.ns.live_locks_if(want.wants_locks()).await
    }

    /// One of the write slots shared by PUT and COPY.
    async fn write_slot(&self) -> Result<OwnedSemaphorePermit, Response> {
        slot(
            &self.dav.writes,
            self.dav.write_permit_wait,
            "too many uploads and copies at once",
        )
        .await
    }

    async fn put(&self, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        let mut body = BodyReader::new(body, self.dav.body_idle);
        let response = self.put_from(&parts.headers, &mut body).await;
        // A refused upload: what the client still sends is read and
        // discarded first, so that it receives the answer (linger.rs);
        // not when it still waits for `100 Continue`.
        if !response.status().is_success()
            && !body.ended()
            && (body.polled() || !linger::expects_continue(&parts.headers))
        {
            linger::discard(body.into_stream()).await;
        }
        response
    }

    async fn put_from(&self, headers: &HeaderMap, body: &mut BodyReader) -> Response {
        if self.path.is_root() {
            return status(StatusCode::METHOD_NOT_ALLOWED);
        }
        if headers.contains_key(header::CONTENT_RANGE) {
            return plain(StatusCode::BAD_REQUEST, "partial PUT is not supported");
        }
        let Some(len) = declared_length(headers) else {
            return plain(
                StatusCode::LENGTH_REQUIRED,
                "PUT needs a Content-Length (chunked uploads are not accepted)",
            );
        };
        // Before the upload, not only at its commit: a refused name would
        // otherwise be staged, encoded, and uploaded to the accounts on
        // every client retry.
        if let Err(e) = self.dav.ns.check_write_spelling(&self.path).await {
            return namespace_error(e, &self.path);
        }
        let current = match self.stat(&self.path).await {
            Ok(node) => node,
            Err(response) => return response,
        };
        if current
            .as_ref()
            .is_some_and(|n| n.kind == NodeKind::Directory)
        {
            return status(StatusCode::METHOD_NOT_ALLOWED);
        }
        // From here on, a failure (or this handler being dropped with its
        // connection) protects the current version from the client's
        // cleanup DELETE (failed.rs).
        let attempt = PutAttempt::new(
            Arc::clone(&self.dav.failed),
            Arc::clone(&self.dav.clock),
            FailedUploads::key(self.holder, &self.path),
            current.as_ref().and_then(|n| n.current_version),
        );
        let current_etag = current.as_ref().and_then(|n| n.etag);
        let mut precondition = match put_precondition(headers, current_etag) {
            Ok(precondition) => precondition,
            Err(response) => return response,
        };
        // The `If` header's ETag conditions saw the file too: the commit
        // must find the version they saw.
        if let Some(pin) = self.if_pin {
            if current.as_ref().map(NodePin::of) != Some(pin) {
                return status(StatusCode::PRECONDITION_FAILED);
            }
            if let (CommitPrecondition::Any | CommitPrecondition::MustExist, Some(version)) =
                (precondition, pin.version)
            {
                precondition = CommitPrecondition::CurrentVersion(version);
            }
        }
        if let Err(e) = self.dav.ns.check_writable(&self.path, self.actor).await {
            return namespace_error(e, &self.path);
        }
        let hosts = match self.dav.write_hosts(&self.path).await {
            Ok(hosts) => hosts,
            Err(response) => return response,
        };
        let _slot = match self.write_slot().await {
            Ok(permit) => permit,
            Err(response) => return response,
        };
        let staged = match self.dav.pool.write(&hosts, len, body).await {
            Ok(staged) => staged,
            Err(_) if body.timed_out() => return request_timeout(),
            Err(e) => return pool_error(e, &self.path),
        };
        // From here until the commit or abandonment, a dropped handler
        // leaves the version to `Dav::cleanup`.
        let guard = self.dav.pool.guard_staged(staged.version);
        match self
            .dav
            .pool
            .commit_as(staged.version, &self.path, precondition, self.actor)
            .await
        {
            Ok(node) => {
                guard.disarm();
                attempt.succeeded();
                let mut response = status(if current.is_some() {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::CREATED
                });
                if let Some(etag) = node.etag {
                    set_etag(&mut response, etag);
                }
                response
            }
            Err(e) => {
                // If this fails, the guard hands the version to the cleanup.
                if self.dav.pool.abandon(staged.version).await.is_ok() {
                    guard.disarm();
                }
                pool_error(e, &self.path)
            }
        }
    }

    // ------------------------------------------------------------ DELETE, MKCOL

    async fn delete(&self, request: Request) -> Response {
        if let Some(depth) = request.headers().get("depth")
            && depth.as_bytes() != b"infinity"
        {
            return plain(StatusCode::BAD_REQUEST, "DELETE needs Depth: infinity");
        }
        let mut pin = self.if_pin;
        if request.headers().contains_key(header::IF_MATCH) {
            let node = match self.stat(&self.path).await {
                Ok(node) => node,
                Err(response) => return response,
            };
            let etag = node.as_ref().and_then(|n| n.etag);
            if condition(request.headers(), &header::IF_MATCH, etag) != Some(true) {
                return status(StatusCode::PRECONDITION_FAILED);
            }
            pin = match join_pins(pin, node.as_ref().map(NodePin::of)) {
                Some(pin) => pin,
                None => return status(StatusCode::PRECONDITION_FAILED),
            };
        }
        let key = FailedUploads::key(self.holder, &self.path);
        if let Some(replaced) = self.dav.failed.protected(&key, self.dav.now_ms()) {
            let current = match self.stat(&self.path).await {
                Ok(node) => node.and_then(|n| n.current_version),
                Err(response) => return response,
            };
            if current == Some(replaced) {
                return plain(
                    StatusCode::CONFLICT,
                    "this device's last upload to this path failed and its committed \
                     version was kept; repeat the delete later to remove it",
                );
            }
        }
        match self
            .dav
            .ns
            .delete_checked(&self.path, pin, self.actor)
            .await
        {
            Ok(_) => status(StatusCode::NO_CONTENT),
            // Nothing to delete, whichever component is missing.
            Err(NamespaceError::NotFound(_) | NamespaceError::NotADirectory(_)) => {
                status(StatusCode::NOT_FOUND)
            }
            Err(e) => namespace_error(e, &self.path),
        }
    }

    async fn mkcol(&self, request: Request) -> Response {
        let has_body = declared_length(request.headers()).is_some_and(|n| n > 0)
            || request.headers().contains_key(header::TRANSFER_ENCODING);
        if has_body {
            return status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        match self.dav.ns.create_dir_as(&self.path, self.actor).await {
            Ok(_) => status(StatusCode::CREATED),
            Err(NamespaceError::AlreadyExists(_)) => status(StatusCode::METHOD_NOT_ALLOWED),
            Err(e) => namespace_error(e, &self.path),
        }
    }

    // ------------------------------------------------------------ COPY, MOVE

    async fn copy_or_move(&self, request: Request, is_move: bool) -> Response {
        let host = host_of(&request);
        let headers = request.headers();
        let Some(destination) = headers.get("destination").and_then(|v| v.to_str().ok()) else {
            return plain(StatusCode::BAD_REQUEST, "a Destination header is required");
        };
        let to = match href::destination(destination, host.as_deref()) {
            Ok(to) => to,
            Err(HrefError::OtherServer | HrefError::OutsideDav) => {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    "the destination is not on this server",
                );
            }
            Err(e) => return href_error(&e),
        };
        let mode = match headers.get("overwrite").map(HeaderValue::as_bytes) {
            None | Some(b"T") => MoveMode::Replace,
            Some(b"F") => MoveMode::NoReplace,
            Some(_) => return plain(StatusCode::BAD_REQUEST, "Overwrite must be T or F"),
        };
        let depth = match headers.get("depth").map(HeaderValue::as_bytes) {
            None | Some(b"infinity") => CopyDepth::Infinity,
            Some(b"0") if !is_move => CopyDepth::Zero,
            Some(_) => return plain(StatusCode::BAD_REQUEST, "unsupported Depth"),
        };
        if self.path.is_root() {
            return status(StatusCode::FORBIDDEN);
        }
        // The same resource (a case-only rename is a real MOVE).
        if to == self.path {
            return plain(StatusCode::FORBIDDEN, "source and destination are the same");
        }
        // A missing source is 404; a missing component found later can
        // only be the destination's parent, which is 409.
        let source = match self.stat(&self.path).await {
            Ok(Some(node)) => node,
            Ok(None) => return status(StatusCode::NOT_FOUND),
            Err(response) => return response,
        };
        let mut pin = self.if_pin;
        if headers.contains_key(header::IF_MATCH) {
            if condition(headers, &header::IF_MATCH, source.etag) != Some(true) {
                return status(StatusCode::PRECONDITION_FAILED);
            }
            pin = match join_pins(pin, Some(NodePin::of(&source))) {
                Some(pin) => pin,
                None => return status(StatusCode::PRECONDITION_FAILED),
            };
        }
        // Only decides 201 against 204; the operation itself is atomic.
        let existed = match self.dav.ns.stat(&to).await {
            Ok(node) => node.id != source.id,
            Err(_) => false,
        };
        let result = if is_move {
            self.dav
                .ns
                .move_node_checked(&self.path, &to, mode, pin, self.actor)
                .await
                .map(|_| ())
                .map_err(PoolError::Namespace)
        } else {
            // The copy is a new node: it inherits its new parent's targets.
            let parent = to.split_last().map_or_else(NamespacePath::root, |(p, _)| p);
            let hosts = match self.dav.write_hosts(&parent).await {
                Ok(hosts) => hosts,
                Err(response) => return response,
            };
            let _slot = match self.write_slot().await {
                Ok(permit) => permit,
                Err(response) => return response,
            };
            self.dav
                .pool
                .copy_checked(&self.path, &to, mode, depth, pin, &hosts, self.actor)
                .await
                .map(|_| ())
        };
        match result {
            Ok(()) => status(if existed {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::CREATED
            }),
            // Overwrite: F onto an existing destination.
            Err(PoolError::Namespace(NamespaceError::AlreadyExists(_))) => {
                status(StatusCode::PRECONDITION_FAILED)
            }
            Err(e) => pool_error(e, &self.path),
        }
    }

    // ------------------------------------------------------------ properties

    async fn propfind(&self, request: Request) -> Response {
        let depth = match request.headers().get("depth").map(HeaderValue::as_bytes) {
            Some(b"0") => 0,
            Some(b"1") => 1,
            None | Some(b"infinity") => {
                return xml_response(
                    StatusCode::FORBIDDEN,
                    xml::error_body("propfind-finite-depth", &[]),
                );
            }
            Some(_) => return plain(StatusCode::BAD_REQUEST, "unsupported Depth"),
        };
        let body = match read_xml_body(request, self.dav.body_idle).await {
            Ok(body) => body,
            Err(response) => return response,
        };
        let want = match xml::propfind(&body) {
            Ok(want) => want,
            Err(e) => return xml_error(&e),
        };
        let node = match self.stat(&self.path).await {
            Ok(Some(node)) => node,
            Ok(None) => return status(StatusCode::NOT_FOUND),
            Err(response) => return response,
        };
        let locks = match self.locks_for(&want).await {
            Ok(locks) => locks,
            Err(e) => return namespace_error(e, &self.path),
        };
        let now = self.dav.now_ms();
        let mut ms = Multistatus::new();
        write_response(&mut ms, &self.path, &node, &want, &locks, now);
        if depth == 0 || node.kind != NodeKind::Directory {
            return xml_response(StatusCode::MULTI_STATUS, ms.finish());
        }
        // Depth 1: the members follow page by page as the body streams.
        let page_len = u32::try_from(PAGE_ECHO_BYTES / want.echo_bytes().max(1))
            .unwrap_or(LIST_PAGE)
            .clamp(1, LIST_PAGE);
        let head = ms.take();
        let dav = Arc::clone(self.dav);
        let dir = self.path.clone();
        let pages = stream::unfold(Some(None), move |state| {
            let dav = Arc::clone(&dav);
            let dir = dir.clone();
            let want = want.clone();
            async move {
                let cursor = state?;
                let page = match dav.ns.list_dir(&dir, cursor.as_ref(), page_len).await {
                    Ok(page) => page,
                    Err(e) => {
                        let error = std::io::Error::other(e.to_string());
                        return Some((Err(error), None));
                    }
                };
                let wanted = want.wants_locks();
                let locks = match dav.ns.live_locks_if(wanted).await {
                    Ok(locks) => locks,
                    Err(e) => return Some((Err(std::io::Error::other(e.to_string())), None)),
                };
                let now = dav.now_ms();
                let mut ms = Multistatus::fragment();
                for entry in &page.entries {
                    let Ok(name) = crate::namespace::Name::new(entry.name.clone()) else {
                        continue;
                    };
                    write_response(&mut ms, &dir.join(name), entry, &want, &locks, now);
                }
                let mut chunk = ms.take();
                let next = match page.next {
                    Some(cursor) => Some(Some(cursor)),
                    None => {
                        chunk.push_str(xml::MULTISTATUS_END);
                        None
                    }
                };
                Some((Ok::<_, std::io::Error>(chunk), next))
            }
        });
        let body = Body::from_stream(stream::once(async move { Ok(head) }).chain(pages));
        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::MULTI_STATUS;
        insert(&mut response, header::CONTENT_TYPE, XML_TYPE);
        response
    }

    async fn proppatch(&self, request: Request) -> Response {
        let body = match read_xml_body(request, self.dav.body_idle).await {
            Ok(body) => body,
            Err(response) => return response,
        };
        let names = match xml::proppatch(&body) {
            Ok(names) => names,
            Err(e) => return xml_error(&e),
        };
        let node = match self.stat(&self.path).await {
            Ok(Some(node)) => node,
            Ok(None) => return status(StatusCode::NOT_FOUND),
            Err(response) => return response,
        };
        // No property can be changed: properties are not stored (ADR 0011
        // section 3). Each one is refused; nothing is pretended.
        let mut ms = Multistatus::new();
        ms.begin(&href(&self.path, node.kind == NodeKind::Directory));
        let props: Vec<String> = names.iter().map(PropName::empty_element).collect();
        ms.propstat("403 Forbidden", &props);
        ms.end();
        xml_response(StatusCode::MULTI_STATUS, ms.finish())
    }

    // ------------------------------------------------------------ LOCK, UNLOCK

    async fn lock(&self, request: Request, lists: &[List]) -> Response {
        let timeout = lock_timeout(request.headers());
        let depth = match request.headers().get("depth").map(HeaderValue::as_bytes) {
            None | Some(b"infinity") => LockDepth::Infinity,
            Some(b"0") => LockDepth::Zero,
            Some(_) => return plain(StatusCode::BAD_REQUEST, "LOCK Depth must be 0 or infinity"),
        };
        let body = match read_xml_body(request, self.dav.body_idle).await {
            Ok(body) => body,
            Err(response) => return response,
        };
        if body.trim().is_empty() {
            // A refresh: the token comes from the If header.
            let token = ifheader::submitted_tokens(lists)
                .iter()
                .find_map(|t| LockToken::parse(t));
            let Some(token) = token else {
                return plain(
                    StatusCode::BAD_REQUEST,
                    "a lock refresh needs its token in If",
                );
            };
            return match self
                .dav
                .ns
                .refresh_lock(&self.path, &token, timeout, self.actor)
                .await
            {
                Ok(lock) => lock_reply(StatusCode::OK, &lock, self.dav.now_ms(), false),
                Err(NamespaceError::LockNotFound) => status(StatusCode::PRECONDITION_FAILED),
                Err(e) => namespace_error(e, &self.path),
            };
        }
        let info = match xml::lockinfo(&body) {
            Ok(info) => info,
            Err(e) => return xml_error(&e),
        };
        if !info.exclusive {
            return plain(
                StatusCode::PRECONDITION_FAILED,
                "only exclusive locks exist",
            );
        }
        let request = LockRequest {
            depth,
            owner: info.owner,
            timeout,
        };
        match self.dav.ns.lock(&self.path, request, self.actor).await {
            Ok(outcome) => {
                let code = if outcome.created {
                    StatusCode::CREATED
                } else {
                    StatusCode::OK
                };
                lock_reply(code, &outcome.lock, self.dav.now_ms(), true)
            }
            Err(NamespaceError::Locked { path }) => xml_response(
                StatusCode::LOCKED,
                xml::error_body("no-conflicting-lock", &[href(&path, false)]),
            ),
            Err(e) => namespace_error(e, &self.path),
        }
    }

    async fn unlock(&self, request: Request) -> Response {
        let token = request
            .headers()
            .get("lock-token")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| {
                v.trim()
                    .strip_prefix('<')?
                    .strip_suffix('>')
                    .map(str::to_owned)
            })
            .and_then(|t| LockToken::parse(&t));
        let Some(token) = token else {
            return plain(StatusCode::BAD_REQUEST, "UNLOCK needs a Lock-Token header");
        };
        match self.dav.ns.unlock(&self.path, &token, self.actor).await {
            Ok(()) => status(StatusCode::NO_CONTENT),
            Err(e) => namespace_error(e, &self.path),
        }
    }
}

// ---------------------------------------------------------------- properties

const LIVE_PROPS: [&str; 9] = [
    "creationdate",
    "displayname",
    "getcontentlength",
    "getcontenttype",
    "getetag",
    "getlastmodified",
    "lockdiscovery",
    "resourcetype",
    "supportedlock",
];

/// A permit of `slots`, or 503 with `Retry-After` after `wait`.
async fn slot(
    slots: &Arc<Semaphore>,
    wait: Duration,
    busy: &'static str,
) -> Result<OwnedSemaphorePermit, Response> {
    match tokio::time::timeout(wait, Arc::clone(slots).acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) => Err(status(StatusCode::SERVICE_UNAVAILABLE)),
        Err(_) => {
            let mut response = plain(StatusCode::SERVICE_UNAVAILABLE, busy);
            insert(&mut response, header::RETRY_AFTER, BUSY_RETRY_AFTER_SECS);
            Err(response)
        }
    }
}

fn write_response(
    ms: &mut Multistatus,
    path: &NamespacePath,
    node: &Node,
    want: &PropFind,
    locks: &[LockInfo],
    now: i64,
) {
    let collection = node.kind == NodeKind::Directory;
    ms.begin(&href(path, collection));
    match want {
        PropFind::PropName => {
            let names: Vec<String> = LIVE_PROPS
                .iter()
                .filter(|name| prop_value(name, path, node, locks, now).is_some())
                .map(|name| format!("<D:{name}/>"))
                .collect();
            ms.propstat("200 OK", &names);
        }
        PropFind::AllProp => {
            let found: Vec<String> = LIVE_PROPS
                .iter()
                .filter_map(|name| prop_value(name, path, node, locks, now))
                .collect();
            ms.propstat("200 OK", &found);
        }
        PropFind::Prop(names) => {
            let mut found = Vec::new();
            let mut missing = Vec::new();
            for name in names {
                let value = if name.ns.as_deref() == Some(xml::DAV) {
                    prop_value(&name.local, path, node, locks, now)
                } else {
                    None
                };
                match value {
                    Some(value) => found.push(value),
                    None => missing.push(name.empty_element()),
                }
            }
            ms.propstat("200 OK", &found);
            ms.propstat("404 Not Found", &missing);
        }
    }
    ms.end();
}

/// A live property's XML for `node`, or `None` if it has none.
fn prop_value(
    name: &str,
    path: &NamespacePath,
    node: &Node,
    locks: &[LockInfo],
    now: i64,
) -> Option<String> {
    let file = node.kind == NodeKind::File;
    Some(match name {
        "creationdate" => format!(
            "<D:creationdate>{}</D:creationdate>",
            iso_date(node.created_at_ms)
        ),
        "displayname" => format!(
            "<D:displayname>{}</D:displayname>",
            quick_xml::escape::escape(node.name.as_str())
        ),
        "getcontentlength" if file => format!(
            "<D:getcontentlength>{}</D:getcontentlength>",
            node.size_bytes?
        ),
        "getcontenttype" if file => {
            "<D:getcontenttype>application/octet-stream</D:getcontenttype>".to_owned()
        }
        "getetag" if file => format!(
            "<D:getetag>{}</D:getetag>",
            quick_xml::escape::escape(node.etag?.to_string())
        ),
        "getlastmodified" => format!(
            "<D:getlastmodified>{}</D:getlastmodified>",
            http_date(node.modified_at_ms)
        ),
        "lockdiscovery" => {
            let mut out = String::from("<D:lockdiscovery>");
            for lock in locks.iter().filter(|l| lock_covers(l, path)) {
                out.push_str(&active_lock(lock, now));
            }
            out.push_str("</D:lockdiscovery>");
            out
        }
        "resourcetype" if file => "<D:resourcetype/>".to_owned(),
        "resourcetype" => "<D:resourcetype><D:collection/></D:resourcetype>".to_owned(),
        "supportedlock" => "<D:supportedlock><D:lockentry><D:lockscope><D:exclusive/>\
             </D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry></D:supportedlock>"
            .to_owned(),
        _ => return None,
    })
}

/// Whether `lock` covers `path`: rooted there, or depth infinity above it.
/// Compared by name keys, as the namespace looks names up.
fn lock_covers(lock: &LockInfo, path: &NamespacePath) -> bool {
    let root = lock.root.components();
    let target = path.components();
    if root.len() > target.len() {
        return false;
    }
    let prefix = root.iter().zip(target).all(|(a, b)| a.key() == b.key());
    prefix && (root.len() == target.len() || lock.depth == LockDepth::Infinity)
}

fn active_lock(lock: &LockInfo, now: i64) -> String {
    let depth = match lock.depth {
        LockDepth::Zero => "0",
        LockDepth::Infinity => "infinity",
    };
    let remaining = ((lock.expires_at_ms - now).max(0) + 999) / 1000;
    let owner = lock
        .owner
        .as_deref()
        .map(|o| format!("<D:owner>{}</D:owner>", xml::safe_owner(o)))
        .unwrap_or_default();
    format!(
        "<D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/>\
         </D:lockscope><D:depth>{depth}</D:depth>{owner}<D:timeout>Second-{remaining}</D:timeout>\
         <D:locktoken><D:href>{}</D:href></D:locktoken><D:lockroot><D:href>{}</D:href>\
         </D:lockroot></D:activelock>",
        lock.token,
        quick_xml::escape::escape(href(&lock.root, false))
    )
}

fn lock_reply(code: StatusCode, lock: &LockInfo, now: i64, with_token: bool) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:prop xmlns:D=\"DAV:\"><D:lockdiscovery>{}\
         </D:lockdiscovery></D:prop>",
        active_lock(lock, now)
    );
    let mut response = xml_response(code, body);
    if with_token {
        insert(&mut response, "lock-token", &format!("<{}>", lock.token));
    }
    response
}

// ---------------------------------------------------------------- headers

fn options() -> Response {
    let mut response = status(StatusCode::OK);
    insert(&mut response, "dav", "1, 2");
    insert(&mut response, header::ALLOW, ALLOW);
    insert(&mut response, "ms-author-via", "DAV");
    response
}

/// The authority the client addressed: the Host header (HTTP/1.1), else
/// the request target's authority (HTTP/2 `:authority`).
fn host_of(request: &Request) -> Option<String> {
    match request.headers().get(header::HOST) {
        Some(value) => value.to_str().ok().map(str::to_owned),
        None => request.uri().authority().map(|a| a.as_str().to_owned()),
    }
}

/// The declared body length: Content-Length, else X-Expected-Entity-Length
/// (sent by some clients with chunked uploads).
fn declared_length(headers: &HeaderMap) -> Option<u64> {
    let parse = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    if headers.contains_key(header::CONTENT_LENGTH) {
        return parse(header::CONTENT_LENGTH.as_str());
    }
    parse("x-expected-entity-length")
}

/// Combines the pins of two condition checks on the same resource. `None`
/// if they saw different states (the resource changed between them), which
/// fails the request.
fn join_pins(a: Option<NodePin>, b: Option<NodePin>) -> Option<Option<NodePin>> {
    match (a, b) {
        (Some(a), Some(b)) if a != b => None,
        (a, b) => Some(a.or(b)),
    }
}

/// Whether the `If-Match` or `If-None-Match` header `name` matches `etag`,
/// or `None` without that header. Every line of the header counts (RFC
/// 9110 section 5.3). `*` matches any existing file; otherwise one listed
/// tag must equal the current one. `If-Match` compares strongly, so a weak
/// tag never matches; `If-None-Match` compares weakly, so `W/"x"` matches
/// `"x"` (RFC 9110 sections 13.1.1, 13.1.2). A line that is not text
/// matches nothing.
fn condition(headers: &HeaderMap, name: &header::HeaderName, etag: Option<ETag>) -> Option<bool> {
    let mut lines = headers.get_all(name).iter().peekable();
    lines.peek()?;
    let Some(current) = etag.map(|etag| etag.to_string()) else {
        return Some(false);
    };
    let weak = name == header::IF_NONE_MATCH;
    Some(lines.any(|line| {
        line.to_str().is_ok_and(|text| {
            text.split(',').map(str::trim).any(|tag| {
                let tag = if weak {
                    tag.strip_prefix("W/").unwrap_or(tag)
                } else {
                    tag
                };
                tag == "*" || tag == current
            })
        })
    }))
}

/// The commit precondition of a PUT. `If-Match` and `If-None-Match` are
/// checked against the current version now and then pinned to it, so the
/// commit fails if the file changed in between.
fn put_precondition(
    headers: &HeaderMap,
    current: Option<ETag>,
) -> Result<CommitPrecondition, Response> {
    let refused = || Err(status(StatusCode::PRECONDITION_FAILED));
    let mut precondition = CommitPrecondition::Any;
    if let Some(matches) = condition(headers, &header::IF_NONE_MATCH, current) {
        if matches {
            return refused();
        }
        precondition = match current {
            Some(etag) => CommitPrecondition::Matches(etag),
            None => CommitPrecondition::MustNotExist,
        };
    }
    if let Some(matches) = condition(headers, &header::IF_MATCH, current) {
        if !matches {
            return refused();
        }
        if let Some(etag) = current {
            precondition = CommitPrecondition::Matches(etag);
        }
    }
    Ok(precondition)
}

/// The byte range a GET asks for. `Ok(None)` serves everything: no Range,
/// several ranges, a malformed one (ignored, RFC 9110), or an If-Range
/// that does not match. `Err` is an unsatisfiable range.
fn requested_range(
    headers: &HeaderMap,
    size: u64,
    etag: ETag,
) -> Result<Option<std::ops::Range<u64>>, ()> {
    let Some(spec) = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().strip_prefix("bytes="))
    else {
        return Ok(None);
    };
    if let Some(if_range) = headers.get(header::IF_RANGE)
        && if_range.to_str().ok() != Some(etag.to_string().as_str())
    {
        return Ok(None);
    }
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((start, end)) = spec.trim().split_once('-') else {
        return Ok(None);
    };
    let number = |s: &str| s.trim().parse::<u64>().ok();
    let range = match (start.trim().is_empty(), end.trim().is_empty()) {
        (true, false) => {
            let Some(suffix) = number(end) else {
                return Ok(None);
            };
            if suffix == 0 || size == 0 {
                return Err(());
            }
            size.saturating_sub(suffix)..size
        }
        (false, _) => {
            let Some(first) = number(start) else {
                return Ok(None);
            };
            let last = if end.trim().is_empty() {
                u64::MAX
            } else {
                match number(end) {
                    Some(last) if last >= first => last,
                    _ => return Ok(None),
                }
            };
            if first >= size {
                return Err(());
            }
            first..last.saturating_add(1).min(size)
        }
        (true, true) => return Ok(None),
    };
    Ok(Some(range))
}

/// `Timeout: Second-N` or `Infinite` (the first understood entry).
fn lock_timeout(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get("timeout")?.to_str().ok()?;
    for entry in value.split(',').map(str::trim) {
        if entry.eq_ignore_ascii_case("infinite") {
            return None;
        }
        if let Some(secs) = entry
            .strip_prefix("Second-")
            .and_then(|s| s.parse::<u64>().ok())
        {
            return Some(Duration::from_secs(secs));
        }
    }
    None
}

/// The XML body of `request`, at most [`XML_BODY_LIMIT`] bytes. A client
/// that pauses sending for longer than `idle` gets 408.
async fn read_xml_body(request: Request, idle: Duration) -> Result<String, Response> {
    let mut stream = request.into_body().into_data_stream();
    let mut bytes = Vec::new();
    loop {
        match tokio::time::timeout(idle, stream.next()).await {
            Err(_) => return Err(request_timeout()),
            Ok(None) => break,
            Ok(Some(Err(_))) => {
                return Err(plain(
                    StatusCode::BAD_REQUEST,
                    "the XML body could not be read",
                ));
            }
            Ok(Some(Ok(chunk))) => {
                if bytes.len().saturating_add(chunk.len()) > XML_BODY_LIMIT {
                    return Err(plain(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "the XML body is too large",
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
        }
    }
    String::from_utf8(bytes)
        .map_err(|_| plain(StatusCode::BAD_REQUEST, "the XML body is not UTF-8"))
}

// ---------------------------------------------------------------- responses

fn status(code: StatusCode) -> Response {
    let mut response = code.into_response();
    if code != StatusCode::NOT_MODIFIED && code != StatusCode::NO_CONTENT {
        insert(&mut response, header::CONTENT_LENGTH, "0");
    }
    response
}

fn insert(response: &mut Response, name: impl header::IntoHeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, value);
    }
}

fn set_etag(response: &mut Response, etag: ETag) {
    insert(response, header::ETAG, &etag.to_string());
}

fn xml_response(code: StatusCode, body: String) -> Response {
    let mut response = (code, body).into_response();
    insert(&mut response, header::CONTENT_TYPE, XML_TYPE);
    response
}

fn xml_error(error: &XmlError) -> Response {
    match error {
        XmlError::TooLarge => plain(StatusCode::PAYLOAD_TOO_LARGE, "the XML body is too large"),
        _ => plain(StatusCode::BAD_REQUEST, "the XML body is not acceptable"),
    }
}

fn href_error(error: &HrefError) -> Response {
    match error {
        HrefError::OutsideDav | HrefError::OtherServer => status(StatusCode::NOT_FOUND),
        HrefError::BadEncoding
        | HrefError::EncodedSeparator
        | HrefError::BadUri
        | HrefError::Invalid(_) => plain(StatusCode::BAD_REQUEST, "invalid path or name"),
    }
}

/// The client stopped sending its body: 408, and the connection is closed
/// rather than reused, since the rest of the body may still arrive.
fn request_timeout() -> Response {
    let mut response = plain(
        StatusCode::REQUEST_TIMEOUT,
        "the client stopped sending the body",
    );
    insert(&mut response, header::CONNECTION, "close");
    response
}

fn unavailable() -> Response {
    let mut response = plain(
        StatusCode::SERVICE_UNAVAILABLE,
        "the content is temporarily unavailable",
    );
    insert(&mut response, header::RETRY_AFTER, RETRY_AFTER_SECS);
    response
}

/// Maps a namespace error to its WebDAV status (docs/access-and-mounting.md
/// section 5). `target` is the request's path: a missing target is 404, a
/// missing parent 409.
fn namespace_error(error: NamespaceError, target: &NamespacePath) -> Response {
    match error {
        NamespaceError::InvalidPath(_) => plain(StatusCode::BAD_REQUEST, "invalid path or name"),
        NamespaceError::NotFound(missing) if missing == *target => status(StatusCode::NOT_FOUND),
        NamespaceError::NotFound(_) | NamespaceError::NotADirectory(_) => {
            plain(StatusCode::CONFLICT, "a parent collection does not exist")
        }
        NamespaceError::AlreadyExists(_) | NamespaceError::PreconditionFailed { .. } => {
            status(StatusCode::PRECONDITION_FAILED)
        }
        NamespaceError::IsADirectory(_) => status(StatusCode::METHOD_NOT_ALLOWED),
        NamespaceError::SpellingConflict { .. } => plain(
            StatusCode::CONFLICT,
            "an existing entry has this name in another case; use its exact name",
        ),
        NamespaceError::RootImmutable(_)
        | NamespaceError::MoveIntoSelf { .. }
        | NamespaceError::DestinationContainsSource { .. }
        | NamespaceError::NotPermitted(_)
        | NamespaceError::NoLockHolder => status(StatusCode::FORBIDDEN),
        NamespaceError::Locked { path } => xml_response(
            StatusCode::LOCKED,
            xml::error_body("lock-token-submitted", &[href(&path, false)]),
        ),
        NamespaceError::LockNotFound => xml_response(
            StatusCode::CONFLICT,
            xml::error_body("lock-token-matches-request-uri", &[]),
        ),
        NamespaceError::LockNotHeld => plain(
            StatusCode::FORBIDDEN,
            "the lock belongs to another credential",
        ),
        NamespaceError::LockOwnerTooLong(_) => {
            plain(StatusCode::BAD_REQUEST, "the lock owner is too long")
        }
        NamespaceError::TooManyLocks(_) => unavailable(),
        NamespaceError::TooManyNodes { .. } => status(StatusCode::INSUFFICIENT_STORAGE),
        NamespaceError::NoMirrorTarget(_) => plain(
            StatusCode::INSUFFICIENT_STORAGE,
            "the mirror policy names no host for this path",
        ),
        NamespaceError::SizeTooLarge(_) => status(StatusCode::PAYLOAD_TOO_LARGE),
        NamespaceError::Fenced(rejected) => fenced(&rejected),
        other => internal_error("namespace", &other),
    }
}

fn fenced(rejected: &FenceRejected) -> Response {
    match rejected {
        FenceRejected::ReadOnly => {
            plain(StatusCode::FORBIDDEN, "this device credential is read-only")
        }
        FenceRejected::CredentialInvalid => {
            super::guard::challenge("the credential is no longer valid")
        }
        FenceRejected::Check(e) => internal_error("credential check", e),
    }
}

/// Maps a pool error: temporary lack of shards or of a complete host is
/// 503 with Retry-After; capacity and staging exhaustion 507; body framing
/// errors 400 (DAV-5).
fn pool_error(error: PoolError, target: &NamespacePath) -> Response {
    match error {
        PoolError::Namespace(e) => namespace_error(e, target),
        PoolError::Fenced(rejected) => fenced(&rejected),
        PoolError::WriteAborted { cause, .. } => pool_error(*cause, target),
        PoolError::NotEnoughShards { .. }
        | PoolError::NoCompleteHost { .. }
        | PoolError::HostsOut { .. } => unavailable(),
        PoolError::NoHostPlaced { .. } => status(StatusCode::INSUFFICIENT_STORAGE),
        PoolError::Format(FormatError::Io(e)) if e.kind() == std::io::ErrorKind::StorageFull => {
            let _ = internal_error("staging", &e);
            status(StatusCode::INSUFFICIENT_STORAGE)
        }
        PoolError::Staging(e) => {
            let _ = internal_error("staging", &e);
            status(StatusCode::INSUFFICIENT_STORAGE)
        }
        PoolError::BodyTooShort { .. } | PoolError::BodyTooLong { .. } | PoolError::Body(_) => {
            plain(
                StatusCode::BAD_REQUEST,
                "the body does not match its length",
            )
        }
        PoolError::RangeNotSatisfiable { .. } => status(StatusCode::RANGE_NOT_SATISFIABLE),
        other => internal_error("content", &other),
    }
}

// ---------------------------------------------------------------- dates

fn http_date(unix_ms: i64) -> String {
    let ms = u64::try_from(unix_ms).unwrap_or(0);
    httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_millis(ms))
}

/// RFC 3339 UTC, e.g. `2026-12-08T10:15:30Z`.
fn iso_date(unix_ms: i64) -> String {
    let (year, month, day) = crate::clock::utc_date(unix_ms);
    let secs = unix_ms.div_euclid(1000).rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn etag() -> ETag {
        ETag {
            version: crate::namespace::FileVersionId::new(7),
            committed_at_ms: 1000,
        }
    }

    #[test]
    fn two_checks_must_have_seen_the_same_node() {
        let pin = |v: Option<i64>| NodePin {
            node: crate::namespace::NodeId::ROOT,
            version: v.map(crate::namespace::FileVersionId::new),
        };
        assert_eq!(join_pins(None, None), Some(None));
        assert_eq!(
            join_pins(Some(pin(Some(1))), None),
            Some(Some(pin(Some(1))))
        );
        assert_eq!(join_pins(None, Some(pin(None))), Some(Some(pin(None))));
        assert_eq!(
            join_pins(Some(pin(Some(1))), Some(pin(Some(1)))),
            Some(Some(pin(Some(1))))
        );
        assert_eq!(join_pins(Some(pin(Some(1))), Some(pin(Some(2)))), None);
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn conditions_read_every_line_and_compare_as_the_rfc_says() {
        let c = |pairs: &[(&'static str, &str)], name: &header::HeaderName| {
            condition(&headers(pairs), name, Some(etag()))
        };
        let (im, inm) = (&header::IF_MATCH, &header::IF_NONE_MATCH);
        assert_eq!(c(&[], im), None);
        // The matching tag on a second line.
        let lines = [("if-match", "\"1.1\""), ("if-match", "\"7.1000\"")];
        assert_eq!(c(&lines, im), Some(true));
        let lines = [
            ("if-none-match", "\"1.1\""),
            ("if-none-match", "\"7.1000\""),
        ];
        assert_eq!(c(&lines, inm), Some(true));
        // Weak tags: never for If-Match, as their strong form for If-None-Match.
        assert_eq!(c(&[("if-match", "W/\"7.1000\"")], im), Some(false));
        assert_eq!(c(&[("if-none-match", "W/\"7.1000\"")], inm), Some(true));
        assert_eq!(c(&[("if-none-match", "W/\"1.1\"")], inm), Some(false));
        // Nothing matches a missing file, not even `*`.
        assert_eq!(
            condition(&headers(&[("if-match", "*")]), im, None),
            Some(false)
        );
        assert_eq!(
            put_precondition(&headers(&[("if-none-match", "W/\"7.1000\"")]), Some(etag()))
                .map_err(|r| r.status()),
            Err(StatusCode::PRECONDITION_FAILED)
        );
    }

    #[test]
    fn ranges_follow_rfc_9110() {
        let r = |spec: &str, size| requested_range(&headers(&[("range", spec)]), size, etag());
        assert_eq!(r("bytes=0-9", 100), Ok(Some(0..10)));
        assert_eq!(r("bytes=90-", 100), Ok(Some(90..100)));
        assert_eq!(r("bytes=90-200", 100), Ok(Some(90..100)));
        assert_eq!(r("bytes=-10", 100), Ok(Some(90..100)));
        assert_eq!(r("bytes=-200", 100), Ok(Some(0..100)));
        assert_eq!(r("bytes=100-", 100), Err(()));
        assert_eq!(r("bytes=-0", 100), Err(()));
        assert_eq!(r("bytes=0-0", 0), Err(()));
        for ignored in [
            "bytes=5-1",
            "bytes=a-b",
            "bytes=0-1,5-6",
            "items=0-1",
            "bytes=-",
        ] {
            assert_eq!(r(ignored, 100), Ok(None), "{ignored}");
        }
        let stale = headers(&[("range", "bytes=0-1"), ("if-range", "\"1.1\"")]);
        assert_eq!(requested_range(&stale, 100, etag()), Ok(None));
        let fresh = headers(&[("range", "bytes=0-1"), ("if-range", "\"7.1000\"")]);
        assert_eq!(requested_range(&fresh, 100, etag()), Ok(Some(0..2)));
    }

    #[test]
    fn put_preconditions_pin_the_observed_version() {
        let p = |pairs: &[(&'static str, &str)], current| {
            put_precondition(&headers(pairs), current).map_err(|r| r.status())
        };
        assert_eq!(p(&[], None), Ok(CommitPrecondition::Any));
        assert_eq!(
            p(&[("if-none-match", "*")], None),
            Ok(CommitPrecondition::MustNotExist)
        );
        assert_eq!(
            p(&[("if-none-match", "*")], Some(etag())),
            Err(StatusCode::PRECONDITION_FAILED)
        );
        assert_eq!(
            p(&[("if-match", "*")], None),
            Err(StatusCode::PRECONDITION_FAILED)
        );
        assert_eq!(
            p(&[("if-match", "\"1.1\", \"7.1000\"")], Some(etag())),
            Ok(CommitPrecondition::Matches(etag()))
        );
        assert_eq!(
            p(&[("if-match", "\"7.999\"")], Some(etag())),
            Err(StatusCode::PRECONDITION_FAILED)
        );
        assert_eq!(
            p(&[("if-none-match", "\"1.1\"")], Some(etag())),
            Ok(CommitPrecondition::Matches(etag()))
        );
        assert_eq!(
            p(&[("if-none-match", "\"7.1000\"")], Some(etag())),
            Err(StatusCode::PRECONDITION_FAILED)
        );
    }

    #[test]
    fn declared_lengths_and_timeouts_parse() {
        assert_eq!(
            declared_length(&headers(&[("content-length", "12")])),
            Some(12)
        );
        assert_eq!(
            declared_length(&headers(&[("x-expected-entity-length", "5")])),
            Some(5)
        );
        assert_eq!(declared_length(&headers(&[("content-length", "x")])), None);
        assert_eq!(declared_length(&headers(&[])), None);
        assert_eq!(
            lock_timeout(&headers(&[("timeout", "Second-600")])),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            lock_timeout(&headers(&[("timeout", "Infinite, Second-5")])),
            None
        );
        assert_eq!(
            lock_timeout(&headers(&[("timeout", "Bogus, Second-5")])),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn only_temporary_unavailability_is_503() {
        let target = NamespacePath::parse("/f").unwrap();
        let temporary = [
            PoolError::NotEnoughShards {
                stripe: 0,
                needed: 3,
                found: 1,
            },
            PoolError::NoCompleteHost {
                version: crate::namespace::FileVersionId::new(1),
                hosts: Vec::new(),
                blocked: Vec::new(),
                failures: Vec::new(),
            },
            PoolError::HostsOut { plans: Vec::new() },
        ];
        for error in temporary {
            let response = pool_error(error, &target);
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()[header::RETRY_AFTER], RETRY_AFTER_SECS);
        }
        let mapped = |e| pool_error(e, &target).status();
        assert_eq!(
            mapped(PoolError::Corrupt("x".into())),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            mapped(PoolError::NoHostPlaced { plans: Vec::new() }),
            StatusCode::INSUFFICIENT_STORAGE
        );
        // The disk ran full while a shard was staged.
        assert_eq!(
            mapped(PoolError::Format(FormatError::Io(
                std::io::ErrorKind::StorageFull.into()
            ))),
            StatusCode::INSUFFICIENT_STORAGE
        );
        assert_eq!(
            mapped(PoolError::BodyTooShort {
                expected: 2,
                got: 1
            }),
            StatusCode::BAD_REQUEST
        );
        let ns = |e| pool_error(PoolError::Namespace(e), &target).status();
        assert_eq!(
            ns(NamespaceError::NotFound(target.clone())),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ns(NamespaceError::NotFound(NamespacePath::root())),
            StatusCode::CONFLICT
        );
        assert_eq!(
            ns(NamespaceError::TooManyLocks(1000)),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            ns(NamespaceError::TooManyNodes { limit: 1 }),
            StatusCode::INSUFFICIENT_STORAGE
        );
        assert_eq!(ns(NamespaceError::LockNotHeld), StatusCode::FORBIDDEN);
        assert_eq!(
            ns(NamespaceError::Corrupt("x".into())),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn dates_are_formatted_for_http_and_webdav() {
        assert_eq!(
            http_date(1_796_000_000_000),
            "Mon, 30 Nov 2026 00:53:20 GMT"
        );
        assert_eq!(iso_date(1_796_000_000_000), "2026-11-30T00:53:20Z");
        assert_eq!(iso_date(1_796_000_000_999), "2026-11-30T00:53:20Z");
    }
}
