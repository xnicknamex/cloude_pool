# Source and decision notes

Updated: 2026-12-07. This revision applies the owner's explicit Rust choice.
The exact inputs reopened were `cloude_pool_v2.zip` and
`cloudpool_rust_assessment.md`. The former supplies requirements, plans, reference
code, and Claude configuration; the latter supplies the detailed Rust investigation.
No external source was newly browsed or dependency implementation audited during
this documentation/package update. URLs below preserve the earlier research's
provenance, not a claim of fresh verification or a compiled dependency set.

## Decision authority and status

Rust is accepted by the owner in [ADR 0002](decisions/0002-language.md).
The earlier Go target and the assessment's instruction to wait for a language
decision are superseded. The rest of the owner requirements remain in [requirements](requirements.md).
Candidate crates, format details, and future acceptance tests are not implemented
features. No provider has been chosen or newly tested for permitted use/capability.

References to `latest` or `main` are research observations, not version pins.
Resolve and review supported versions, lockfile, features, native dependencies,
licenses, and advisories when implementing the relevant milestone. Do not treat
an assessed release and its development branch as interchangeable.

## Rust research carried into this revision

### R1 - Ownership, Cargo, and dependency discipline

- [Rust ownership](https://doc.rust-lang.org/book/ch04-01-what-is-ownership.html)
- [Send and Sync](https://doc.rust-lang.org/book/ch16-04-extensible-concurrency-sync-and-send.html)
- [Cargo package layout](https://doc.rust-lang.org/cargo/guide/project-layout.html)
- [Cargo manifest versus lockfile](https://doc.rust-lang.org/cargo/guide/cargo-toml-vs-cargo-lock.html)
- [RustSec](https://rustsec.org/)

Supports the ownership/concurrency mechanisms, package organization, resolved
dependency tracking, and advisory tooling. Does not prove our buffer budgets,
last-copy safety, nonce handling, recovery, or performance.

### R2 - Runtime, HTTP, sessions, and TLS

- [Tokio spawn_blocking](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html)
- [Tokio JoinHandle](https://docs.rs/tokio/latest/tokio/task/struct.JoinHandle.html)
- [Tokio graceful shutdown](https://tokio.rs/tokio/topics/shutdown)
- [Axum](https://docs.rs/axum/latest/axum/)
- [tower-sessions](https://docs.rs/tower-sessions/latest/tower_sessions/)
- [RustCrypto argon2](https://docs.rs/argon2/latest/argon2/)
- [rustls](https://docs.rs/rustls/latest/rustls/)

Supports the assessment's task/cancellation caveats and candidate HTTP/auth/TLS
components. Session storage is not the canonical authorization design, and the
listed components have not been built together by this revision.

### R3 - Exact WebDAV source and advisory findings

The supplied assessment inspected these v0.12.0 paths and compared relevant main
code. Preserve the release distinction in the DAV regression gates.

- [PUT finalization](https://raw.githubusercontent.com/messense/dav-server-rs/v0.12.0/src/handle_put.rs)
- [GET/HEAD short reads](https://raw.githubusercontent.com/messense/dav-server-rs/v0.12.0/src/handle_gethead.rs)
- [Released COPY/MOVE](https://raw.githubusercontent.com/messense/dav-server-rs/v0.12.0/src/handle_copymove.rs)
- [Development COPY/MOVE](https://raw.githubusercontent.com/messense/dav-server-rs/main/src/handle_copymove.rs)
- [Axum example](https://raw.githubusercontent.com/messense/dav-server-rs/v0.12.0/examples/axum.rs)
- [Fake locks](https://raw.githubusercontent.com/messense/dav-server-rs/v0.12.0/src/fakels.rs)
- [Error mapping](https://raw.githubusercontent.com/messense/dav-server-rs/v0.12.0/src/errors.rs)
- [Advisory GHSA-jj29-x8v4-w733](https://github.com/messense/dav-server-rs/security/advisories/GHSA-jj29-x8v4-w733)

The assessment records the advisory as published 2026-11-09, affecting
0.3.0-0.11.0 and fixed in 0.12.0. These are dated findings, not a complete/current
security certification. Recheck the selected release and all advisories at build
time. Source-level risks are not reproduced failures in a working CloudPool.

### R4 - SQLite and Rust bindings

- [SQLx SQLite connection](https://docs.rs/sqlx/latest/sqlx/sqlite/struct.SqliteConnection.html)
- [rusqlite](https://github.com/rusqlite/rusqlite)
- [SQLite WAL](https://sqlite.org/wal.html)
- [SQLite backup API](https://sqlite.org/backup.html)

Supports background-thread integration, native-build considerations, WAL/writer
semantics, and consistent backup mechanisms. The assessment records WAL-reset
fixes in SQLite 3.51.3 and selected backports. Verify the actual linked build;
the Rust wrapper's version alone does not establish that the fix is present.
No source proves our complete namespace/key/credential recovery design.

### R5 - Coding and cryptography

- [reed-solomon-erasure](https://docs.rs/reed-solomon-erasure/latest/reed_solomon_erasure/)
- [Maintainer request noted by the assessment](https://github.com/rust-rse/reed-solomon-erasure/issues/88)
- [reed-solomon-simd](https://docs.rs/reed-solomon-simd/latest/reed_solomon_simd/)
- [RustCrypto chacha20poly1305](https://docs.rs/chacha20poly1305/latest/chacha20poly1305/)

Supports candidate capability and the assessment's corruption-detection,
maintenance, small-parity benchmarking, and format-compatibility cautions.
Neither codec nor cipher is selected merely by adopting Rust. The prior AES-GCM
direction remains a candidate until a reviewed format decision. No primitive or
library result proves our composed format or end-to-end performance.

### R6 - Testing tools and later provider options

- [Proptest](https://proptest-rs.github.io/proptest/intro.html)
- [Rust Fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html)
- [reqwest](https://docs.rs/reqwest/latest/reqwest/)
- [Apache OpenDAL](https://opendal.apache.org/)

These are assessed options, not bundled tools, approved provider integrations,
or executed tests. Provider libraries remain behind M8. Future tooling needs its
own installation/configuration and actual recorded output.

## Protocol/access references retained from v2

| Source | Scope |
|---|---|
| [RFC 4918](https://www.rfc-editor.org/rfc/rfc4918) | WebDAV collections/methods, locking, and protocol semantics |
| [RFC 7617](https://www.rfc-editor.org/rfc/rfc7617) | Basic authentication and secure transport |
| [Rclone WebDAV](https://rclone.org/webdav/) | Credentials, plain-DAV configuration and limitations |
| [Rclone mount](https://rclone.org/commands/rclone_mount/) | Linux/Windows mounts, WinFsp, caching and write-back |
| [Rclone obscure](https://rclone.org/commands/rclone_obscure/) | Obscuring is not secure config encryption |
| [OWASP password storage](https://cheatsheetseries.owasp.org/cheatsheets/Password_Storage_Cheat_Sheet.html) | Human-password hashing including Argon2id |
| [OWASP sessions](https://cheatsheetseries.owasp.org/cheatsheets/Session_Management_Cheat_Sheet.html) | Session/cookie lifecycle controls |
| [OWASP authorization](https://cheatsheetseries.owasp.org/cheatsheets/Authorization_Cheat_Sheet.html) | Default-deny and per-request authorization |
| [Claude Code memory/rules](https://code.claude.com/docs/en/memory) | Project instructions and scoped rule loading |
| [Claude Code skills](https://code.claude.com/docs/en/skills) | Project skill entrypoints and on-demand procedures |

These retained sources do not certify our mounting, security, or provider behavior.

## Prior GitHub examples retained as context

- [Official skills examples](https://github.com/anthropics/skills)
- [Claude Code repository instructions](https://github.com/anthropics/claude-code/blob/main/CLAUDE.md)
- [Base repository instructions](https://github.com/base/base/blob/main/CLAUDE.md)
- [Superpowers planning](https://github.com/obra/superpowers/blob/main/skills/writing-plans/SKILL.md)
- [Superpowers verification](https://github.com/obra/superpowers/blob/main/skills/verification-before-completion/SKILL.md)

These were reported inspected in the earlier review. They are inspiration, not
vendored dependencies, newly audited code, or authority over owner requirements.
The included project skill has no required third-party skill framework.
