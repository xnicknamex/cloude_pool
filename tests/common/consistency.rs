//! A wrapper that withholds the guarantees a backend does not claim: with
//! `read_after_write` off, each new object is missing from its first `head`
//! or `get`; with `consistent_listing` off, the first listing call after
//! each put or delete returns a stale, empty page. Both settle: the next
//! call sees the truth, as an eventually consistent provider's would.
//! Everything else (G1, G2, G6) is the inner backend's.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use cloude_pool_backend::{
    Backend, BackendError, Body, BoxFuture, Capabilities, ListCursor, ListPage, ObjectName, Quota,
    Sink, StoredObject, check_list_limit,
};

pub struct SimulatedConsistency<B> {
    inner: B,
    caps: Capabilities,
    /// New objects not yet seen by a `head` or `get`.
    unseen: Mutex<HashSet<ObjectName>>,
    /// A put or delete happened since the last listing call.
    listing_stale: AtomicBool,
}

impl<B: Backend> SimulatedConsistency<B> {
    /// `caps` are the claims; only their consistency flags change behavior.
    pub fn new(inner: B, caps: Capabilities) -> Self {
        Self {
            inner,
            caps,
            unseen: Mutex::new(HashSet::new()),
            listing_stale: AtomicBool::new(false),
        }
    }

    /// Whether this read of `name` is the delayed first one.
    fn delayed(&self, name: &ObjectName) -> bool {
        !self.caps.read_after_write
            && self
                .unseen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(name)
    }

    fn changed(&self) {
        if !self.caps.consistent_listing {
            self.listing_stale.store(true, Ordering::Release);
        }
    }
}

impl<B: Backend> Backend for SimulatedConsistency<B> {
    fn capabilities(&self) -> Capabilities {
        self.caps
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
            let stored = self.inner.put(name, len, body).await?;
            self.unseen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(name.clone());
            self.changed();
            Ok(stored)
        })
    }

    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        if self.delayed(name) {
            return Box::pin(async { Err(BackendError::NotFound) });
        }
        self.inner.get(name, range, sink)
    }

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        if self.delayed(name) {
            return Box::pin(async { Err(BackendError::NotFound) });
        }
        self.inner.head(name)
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        if self.listing_stale.swap(false, Ordering::AcqRel) {
            return Box::pin(async move {
                check_list_limit(limit)?;
                Ok(ListPage {
                    objects: Vec::new(),
                    next: None,
                })
            });
        }
        self.inner.list(prefix, cursor, limit)
    }

    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let result = self.inner.delete(name).await;
            if result.is_ok() {
                self.unseen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(name);
                self.changed();
            }
            result
        })
    }
}
