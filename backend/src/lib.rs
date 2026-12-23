//! The storage-account backend contract of cloude_pool and the descriptor
//! of a hoster plugin (ADR 0012). Plugins depend on this crate only, never
//! on the core.
//!
//! # Data-plane rules
//!
//! - **Objects are immutable.** `put` creates a new object or fails with
//!   [`BackendError::AlreadyExists`]; it never overwrites.
//! - **Exact lengths.** `put` stores exactly `len` body bytes or nothing: a
//!   short or long body is [`BackendError::BodyTooShort`] or
//!   [`BackendError::BodyTooLong`] and publishes no object. `get` writes
//!   exactly the requested range or fails; a range past the end is
//!   [`BackendError::RangeNotSatisfiable`], and a short read is
//!   [`BackendError::Integrity`]. Zero-filled or truncated data is never
//!   success. On any `get` error the sink holds an unusable partial prefix.
//! - **Bounded memory.** Bodies stream through buffers of at most
//!   [`STREAM_BUFFER`] bytes; no operation holds a whole object in memory.
//! - **Cancellation is not an outcome.** Dropping a `put` future may or may
//!   not have published the object; callers reconcile with `head`, as for
//!   [`BackendError::UnknownOutcome`]. Dropping never publishes a partial
//!   object. A panic in a put is treated like a drop.
//! - **Listings are evidence, not inventory.** An object missing from a
//!   listing is not proof of deletion.
//! - **Limits are explicit.** [`Limit::Unknown`] is never treated as
//!   unlimited; [`Limit::Unlimited`] requires verified evidence.
//! - **No blocking** on async workers, no detached tasks outliving an
//!   operation, and no secrets, response bodies, or signed URLs in errors
//!   or `Debug` output. Errors are normalized outcomes, not status codes.
//!
//! # Guarantees
//!
//! | | Meaning | Required? |
//! |---|---|---|
//! | G1 | `NotFound` from `head`, `get`, or `delete` states that the account is reachable, authenticated, and correctly scoped, and the object is absent now. Missing containers, permissions, expired auth, and transport errors are never `NotFound`. | Always |
//! | G2 | A `put` error other than `UnknownOutcome` (or the core's own `TimedOut`) means nothing was published and nothing will be ([`BackendError::put_needs_reconciliation`]). | Always |
//! | G3 | After `put` returns `Ok`, `head` and `get` find the object. | [`Capabilities::read_after_write`] |
//! | G4 | After a put returned `UnknownOutcome` (not a dropped future), a following `NotFound` from `head` proves the attempt published nothing and never will. | [`Capabilities::settled_put_absence`] |
//! | G5 | A listing reflects every completed put and delete at once. | [`Capabilities::consistent_listing`] |
//! | G6 | After `delete` returns `Ok` or `NotFound`, `head` returns `NotFound`. | Always |
//!
//! The `contract` feature adds [`contract::run`], a suite every backend
//! should pass on an empty account of its own.

mod backend;
#[cfg(feature = "contract")]
pub mod contract;
mod credential;
mod plugin;

pub use backend::{
    Backend, BackendError, Body, BoxFuture, Capabilities, Limit, ListCursor, ListPage,
    MAX_LIST_LIMIT, MAX_OBJECT_NAME_LEN, ObjectName, Quota, STREAM_BUFFER, Sink, StoredObject,
    Usage, check_list_limit, check_range,
};
pub use credential::{Credential, CredentialError, CredentialStore, Secret};
pub use plugin::{
    AccountConfig, BackendPlugin, CheckedFields, Field, FieldError, FieldKind, FieldRole,
    OpenError, OpenRequest, PluginInfo, Settings, ValidConfig, check_fields, check_settings,
    secret_field,
};
