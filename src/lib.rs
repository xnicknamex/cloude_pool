//! cloude_pool: a single-owner pooled cloud filesystem.
//!
//! M1a scope: validated local configuration, the SQLite metadata store, and
//! the persistent namespace (directories, file metadata, file versions).
//! There is no content storage, authentication, network service, WebDAV,
//! admin UI, mirroring, or provider integration yet.

#![forbid(unsafe_code)]

pub mod config;
pub mod metadata;
pub mod namespace;
pub mod state;
