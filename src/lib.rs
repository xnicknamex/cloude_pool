//! cloude_pool: a single-owner pooled cloud filesystem.
//!
//! Delivered: validated local configuration, the SQLite metadata store, the
//! persistent namespace (directories, file metadata, file versions; M1a),
//! the storage format (`storage::format`; M1b-1), the host/account registry
//! with local-disk accounts and fault injection (`hosts`; M1b-2), per-host
//! placement and capacity reservations (`storage::placement`; M1b-3), the
//! content write/read path (`storage::pool`; M1b-4), and data-key storage
//! with metadata backup and restore (`keys`, `backup`; M1b-5), owner login,
//! sessions, and device credentials (`auth`; M2-1), and the HTTPS service
//! with its authentication boundaries and a minimal device/session page
//! (`http`; M2-2). There is no WebDAV, full admin UI, rate limiting,
//! scheduling, mirroring, or provider integration yet.

#![forbid(unsafe_code)]

pub mod auth;
pub mod backup;
pub mod clock;
pub mod config;
pub mod hosts;
pub mod http;
pub mod keys;
pub mod metadata;
pub mod namespace;
pub mod state;
pub mod storage;
