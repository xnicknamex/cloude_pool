//! cloude_pool: a single-owner pooled cloud filesystem.
//!
//! Delivered: validated local configuration, the SQLite metadata store, the
//! persistent namespace (directories, file metadata, file versions; M1a),
//! the storage format (`storage::format`; M1b-1), the host/account registry
//! with local-disk accounts and fault injection (`hosts`; M1b-2), per-host
//! placement and capacity reservations (`storage::placement`; M1b-3), the
//! content write/read path (`storage::pool`; M1b-4), and data-key storage
//! with metadata backup and restore (`keys`, `backup`; M1b-5), owner login,
//! sessions, and device credentials (`auth`; M2-1), the HTTPS service with
//! its authentication boundaries, a minimal device/session page, and login
//! rate limits (`http`; M2), the WebDAV handler (`http::dav`; M3), and the
//! plugin set and reusable command line (`plugins`, `cli`; M4-0a), the
//! admin pages and scheduled backups (M4), and mirror policy and mirror
//! jobs (`namespace`, `mirrors`; M5), and account health, repair,
//! draining, reclamation, incidents, and the audit log (`hosts`, `mirrors`,
//! `audit`; M6). The backend contract is the
//! `cloude_pool_backend` SDK, re-exported from `hosts`. There is no
//! provider plugin yet.

#![forbid(unsafe_code)]

pub mod audit;
pub mod auth;
pub mod backup;
pub mod cli;
pub mod clock;
pub mod config;
pub mod hosts;
pub mod http;
pub mod keys;
mod log;
pub mod metadata;
pub mod mirrors;
pub mod namespace;
pub mod plugins;
pub mod secrets;
pub mod state;
pub mod storage;
