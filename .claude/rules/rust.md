---
paths:
  - "src/**/*.rs"
  - "tests/**/*.rs"
  - "benches/**/*.rs"
  - "Cargo.toml"
  - "Cargo.lock"
  - "rust-toolchain.toml"
  - "migrations/**"
---
# Rust implementation discipline

Read docs/rust-implementation.md and actual locked crate APIs. Rust is selected;
since M4-0a a two-package workspace: the core package (library and daemon)
and the narrow backend SDK in `backend/` (ADR 0012, decision D1). Plugin and
deployment crates live outside this repository; no workspace of empty
crates. Checks take `--workspace`. Create
and commit the real toolchain pin and lockfile with M1a; never fabricate them.
Candidate crates are not an already tested compatible set.

Use typed IDs, explicit outcomes, bounded streaming/staging, and tracked tasks.
Bound transfers, queues, decoder workspace, CPU work, password hashing, and caches
together. Keep blocking/CPU work off network workers. Do not equate dropped task
handles, cancellation, or task abort with rollback; reconcile persisted intent.
Use explicit async finalization/commit, not Drop, for storage publication.
Rebuilding a table that other tables reference needs a `-- no-transaction`
migration that is safe to run twice. SQLx records it only after the
script ends. Drop and recreate cross-table triggers, keep the AUTOINCREMENT
mark, and guard with `pragma_foreign_key_check` (ADR 0012 section 11).

Default to forbidding unsafe in application code. Do not evade ownership errors
with whole-file clones, detached tasks, or blanket Arc<Mutex<_>> state. Avoid
I/O while holding a mutex or SQL transaction. Dependency unsafe/native code needs
separate review; compiler success does not prove storage or security invariants.

Run focused tests, formatting, Clippy, and full locked tests on code that exists.
Review native requirements, actual SQLite version, advisories, licenses, and
supported target builds. --locked is not a network sandbox. Never label an
unrun platform, mount, crash, or security check passed. Providers remain at M8.
