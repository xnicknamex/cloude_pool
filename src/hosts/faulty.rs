//! Deterministic fault injection around any backend, driven by a [`Clock`]
//! (a [`crate::clock::FakeClock`] in tests). It simulates the account
//! conditions of docs/failure-handling.md through the real contract:
//! outages, expired auth, blocks, rate limits, full quota, corrupt reads,
//! positively missing objects, stale listings, and puts whose reply is lost.
//!
//! Conditions coexist (an account can be full and logged out at once). An
//! operation reports the most severe active condition: blocked, then auth
//! expired, then unavailable, then rate limited. A full quota fails only
//! puts; reads still work.

use std::collections::HashSet;
use std::ops::Range;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::AsyncWrite;

use super::{
    Backend, BackendError, Body, BoxFuture, Capabilities, Limit, ListCursor, ListPage, ObjectName,
    Quota, Sink, StoredObject, Usage,
};
use crate::clock::Clock;

/// An account condition that can be switched on, optionally until a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Condition {
    Unavailable,
    AuthExpired,
    Blocked,
    /// Requests are refused; `retry_after` counts down on the clock when the
    /// condition has an end time, otherwise it is reported as given.
    RateLimited {
        retry_after: Duration,
    },
    QuotaFull,
}

impl Condition {
    fn kind(self) -> u8 {
        match self {
            Self::Unavailable => 0,
            Self::AuthExpired => 1,
            Self::Blocked => 2,
            Self::RateLimited { .. } => 3,
            Self::QuotaFull => 4,
        }
    }
}

#[derive(Debug, Default)]
struct FaultState {
    /// Active conditions with optional end times (clock milliseconds).
    conditions: Vec<(Condition, Option<u64>)>,
    latency: Duration,
    corrupt_reads: bool,
    lose_put_replies: u32,
    existing_put_replies: u32,
    fail_puts_before_store: u32,
    hidden: HashSet<ObjectName>,
    /// While `Some`, names put since then are omitted from listings.
    stale_listing: Option<HashSet<ObjectName>>,
    /// While `Some`, every get (name and range) is recorded.
    gets: Option<Vec<(ObjectName, Range<u64>)>>,
    /// While `Some`, reported instead of the inner backend's capabilities.
    capabilities: Option<Capabilities>,
    /// While `Some`, reported instead of the inner backend's.
    provider_account: Option<String>,
}

/// Shared switchboard for one faulty account. Its mutex guards plain
/// in-memory settings and is never held across an await.
#[derive(Debug, Default)]
pub struct Faults {
    state: Mutex<FaultState>,
}

impl Faults {
    fn lock(&self) -> MutexGuard<'_, FaultState> {
        // A panic elsewhere cannot leave these plain settings inconsistent.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Activates a condition (replacing one of the same kind) until `until`
    /// on the clock, or until cleared.
    pub fn set(&self, condition: Condition, until_ms: Option<u64>) {
        let mut state = self.lock();
        state
            .conditions
            .retain(|(c, _)| c.kind() != condition.kind());
        state.conditions.push((condition, until_ms));
    }

    /// Clears the condition of the same kind as `condition`.
    pub fn clear(&self, condition: Condition) {
        self.lock()
            .conditions
            .retain(|(c, _)| c.kind() != condition.kind());
    }

    /// Reports `capabilities` instead of the inner backend's, or the inner
    /// backend's again with `None`. Only the claims change, not behavior:
    /// this models a backend that does not promise what localdisk does.
    pub fn set_capabilities(&self, capabilities: Option<Capabilities>) {
        self.lock().capabilities = capabilities;
    }

    /// Reports `identity` as the provider account, or the inner backend's
    /// again with `None`.
    pub fn set_provider_account(&self, identity: Option<&str>) {
        self.lock().provider_account = identity.map(str::to_owned);
    }

    /// Delays every operation by `latency` on the clock.
    pub fn set_latency(&self, latency: Duration) {
        self.lock().latency = latency;
    }

    /// Records every get from now on (see [`Faults::recorded_gets`]).
    pub fn record_gets(&self) {
        self.lock().gets = Some(Vec::new());
    }

    /// Gets requested since [`Faults::record_gets`], in order: the object
    /// and the byte range asked for, whether or not it then succeeded.
    pub fn recorded_gets(&self) -> Vec<(ObjectName, Range<u64>)> {
        self.lock().gets.clone().unwrap_or_default()
    }

    /// Successful reads deliver their bytes with the first byte inverted.
    pub fn set_corrupt_reads(&self, on: bool) {
        self.lock().corrupt_reads = on;
    }

    /// The next `n` puts store the object, then report an unknown outcome.
    pub fn lose_put_replies(&self, n: u32) {
        self.lock().lose_put_replies = n;
    }

    /// The next `n` puts report an unknown outcome without storing.
    /// The next `n` puts store their object and then report
    /// [`BackendError::AlreadyExists`], as a provider client does when its
    /// own retry of a put that had already succeeded meets the object.
    pub fn report_existing_after_store(&self, n: u32) {
        self.lock().existing_put_replies = n;
    }

    pub fn fail_puts_before_store(&self, n: u32) {
        self.lock().fail_puts_before_store = n;
    }

    /// Reads, heads, listings, and deletes act as if `name` were missing.
    pub fn hide(&self, name: &ObjectName) {
        self.lock().hidden.insert(name.clone());
    }

    pub fn unhide(&self, name: &ObjectName) {
        self.lock().hidden.remove(name);
    }

    /// Listings omit objects put from now until [`Faults::end_stale_listing`].
    pub fn begin_stale_listing(&self) {
        self.lock().stale_listing = Some(HashSet::new());
    }

    pub fn end_stale_listing(&self) {
        self.lock().stale_listing = None;
    }
}

/// Which operation is asking, for conditions that affect only some.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Check,
    Quota,
    Put,
    Read,
    List,
    Delete,
}

pub struct FaultyBackend<B> {
    inner: B,
    clock: Arc<dyn Clock>,
    faults: Arc<Faults>,
}

impl<B: Backend> FaultyBackend<B> {
    pub fn new(inner: B, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner,
            clock,
            faults: Arc::new(Faults::default()),
        }
    }

    pub fn faults(&self) -> Arc<Faults> {
        Arc::clone(&self.faults)
    }

    pub fn inner(&self) -> &B {
        &self.inner
    }

    /// Waits for configured latency, then reports the most severe active
    /// condition that applies to `op`.
    async fn gate(&self, op: Op) -> Result<(), BackendError> {
        let latency = self.faults.lock().latency;
        if !latency.is_zero() {
            self.clock.sleep(latency).await;
        }
        let now = self.clock.now_ms();
        let mut state = self.faults.lock();
        state
            .conditions
            .retain(|(_, until)| until.is_none_or(|until| now < until));
        let active = |kind: u8| {
            state
                .conditions
                .iter()
                .find(|(c, _)| c.kind() == kind)
                .copied()
        };
        if active(Condition::Blocked.kind()).is_some() {
            return Err(BackendError::Blocked);
        }
        if active(Condition::AuthExpired.kind()).is_some() {
            return Err(BackendError::AuthExpired);
        }
        if active(Condition::Unavailable.kind()).is_some() {
            return Err(BackendError::Unavailable);
        }
        let limited = active(
            Condition::RateLimited {
                retry_after: Duration::ZERO,
            }
            .kind(),
        );
        if let Some((Condition::RateLimited { retry_after }, until)) = limited {
            let retry_after = match until {
                Some(until) => Duration::from_millis(until - now),
                None => retry_after,
            };
            return Err(BackendError::RateLimited {
                retry_after: Some(retry_after),
            });
        }
        if op == Op::Put && active(Condition::QuotaFull.kind()).is_some() {
            return Err(BackendError::QuotaExceeded);
        }
        Ok(())
    }

    fn is_hidden(&self, name: &ObjectName) -> bool {
        self.faults.lock().hidden.contains(name)
    }

    async fn put_inner(
        &self,
        name: &ObjectName,
        len: u64,
        body: Body<'_>,
    ) -> Result<StoredObject, BackendError> {
        self.gate(Op::Put).await?;
        {
            let mut state = self.faults.lock();
            if state.fail_puts_before_store > 0 {
                state.fail_puts_before_store -= 1;
                return Err(BackendError::UnknownOutcome);
            }
        }
        let stored = self.inner.put(name, len, body).await?;
        let mut state = self.faults.lock();
        if let Some(fresh) = &mut state.stale_listing {
            fresh.insert(name.clone());
        }
        if state.lose_put_replies > 0 {
            state.lose_put_replies -= 1;
            return Err(BackendError::UnknownOutcome);
        }
        if state.existing_put_replies > 0 {
            state.existing_put_replies -= 1;
            return Err(BackendError::AlreadyExists);
        }
        Ok(stored)
    }

    async fn get_inner(
        &self,
        name: &ObjectName,
        range: Range<u64>,
        sink: Sink<'_>,
    ) -> Result<(), BackendError> {
        if let Some(gets) = &mut self.faults.lock().gets {
            gets.push((name.clone(), range.clone()));
        }
        self.gate(Op::Read).await?;
        if self.is_hidden(name) {
            return Err(BackendError::NotFound);
        }
        if self.faults.lock().corrupt_reads {
            let mut corrupting = CorruptFirstByte { sink, done: false };
            self.inner.get(name, range, &mut corrupting).await
        } else {
            self.inner.get(name, range, sink).await
        }
    }

    async fn head_inner(&self, name: &ObjectName) -> Result<StoredObject, BackendError> {
        self.gate(Op::Read).await?;
        if self.is_hidden(name) {
            return Err(BackendError::NotFound);
        }
        self.inner.head(name).await
    }

    async fn list_inner(
        &self,
        prefix: &str,
        cursor: Option<&ListCursor>,
        limit: usize,
    ) -> Result<ListPage, BackendError> {
        self.gate(Op::List).await?;
        let mut page = self.inner.list(prefix, cursor, limit).await?;
        let state = self.faults.lock();
        page.objects.retain(|object| {
            !state.hidden.contains(&object.name)
                && state
                    .stale_listing
                    .as_ref()
                    .is_none_or(|fresh| !fresh.contains(&object.name))
        });
        Ok(page)
    }

    async fn delete_inner(&self, name: &ObjectName) -> Result<(), BackendError> {
        self.gate(Op::Delete).await?;
        if self.is_hidden(name) {
            return Err(BackendError::NotFound);
        }
        self.inner.delete(name).await
    }

    async fn quota_inner(&self) -> Result<Quota, BackendError> {
        self.gate(Op::Quota).await?;
        let quota = self.inner.quota().await?;
        let full = self
            .faults
            .lock()
            .conditions
            .iter()
            .any(|(c, _)| c.kind() == Condition::QuotaFull.kind());
        if full {
            // Report the account as exactly full at its current usage.
            let mut full = quota;
            full.bytes = Usage {
                used: quota.bytes.used,
                limit: Limit::Finite(quota.bytes.used),
            };
            return Ok(full);
        }
        Ok(quota)
    }
}

impl<B: Backend> Backend for FaultyBackend<B> {
    /// The inner backend's claims, unless a test replaced them.
    fn capabilities(&self) -> Capabilities {
        let replaced = self.faults.lock().capabilities;
        replaced.unwrap_or_else(|| self.inner.capabilities())
    }

    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            self.gate(Op::Check).await?;
            self.inner.check().await
        })
    }

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>> {
        Box::pin(self.quota_inner())
    }

    fn provider_account(&self) -> BoxFuture<'_, Result<Option<String>, BackendError>> {
        Box::pin(async move {
            self.gate(Op::Check).await?;
            let replaced = self.faults.lock().provider_account.clone();
            match replaced {
                Some(identity) => Ok(Some(identity)),
                None => self.inner.provider_account().await,
            }
        })
    }

    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(self.put_inner(name, len, body))
    }

    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(self.get_inner(name, range, sink))
    }

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(self.head_inner(name))
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        Box::pin(self.list_inner(prefix, cursor, limit))
    }

    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(self.delete_inner(name))
    }
}

/// Forwards writes with the very first byte inverted.
struct CorruptFirstByte<'a> {
    sink: Sink<'a>,
    done: bool,
}

impl AsyncWrite for CorruptFirstByte<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.done || buf.is_empty() {
            return Pin::new(&mut *self.sink).poll_write(cx, buf);
        }
        let flipped = [!buf[0]];
        match Pin::new(&mut *self.sink).poll_write(cx, &flipped) {
            Poll::Ready(Ok(n)) => {
                if n == 1 {
                    self.done = true;
                }
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.sink).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.sink).poll_shutdown(cx)
    }
}
