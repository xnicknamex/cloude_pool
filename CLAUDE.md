# cloude_pool: Claude Code

## Actual state and selected language

Rust is the owner-selected production language (ADR 0002). Start with one Cargo
package containing a library and daemon binary; no mixed-language sidecar.
M1a exists: the Cargo package (`src/config.rs`, `src/state.rs`, `src/metadata.rs`,
`src/namespace/`; one daemon process per state directory, enforced by a lock), the SQLite migrations, and the persistent namespace with a
file-version model that has no content storage. Decisions: ADR 0003. M1b-1
exists: the pure storage format `src/storage/format/` (AES-256-GCM frames,
per-row Reed-Solomon 3+2 / 1+2, shard objects, v1 fixtures; ADR 0004). M1b-2
exists: `src/hosts/` (host/account registry, backend contract, localdisk,
fault wrapper) and `src/clock.rs` (ADR 0005). M1b-3 exists:
`src/storage/placement/` (pure per-host planner, durable capacity ledger and
reservations; ADR 0006). M1b-4 exists: `src/storage/pool/` (staged
write with durable upload intent, one-complete-host commit, verified range
reads, abandon/recovery; ADR 0007). M1b-5 exists: `src/keys.rs` (key file,
recovery key, envelope) and `src/backup/` (encrypted metadata checkpoints to a
local dir and/or accounts, retention, restore; `init-keys`/`restore` CLI;
ADR 0008). M2-1 exists: `src/auth/` (owner Argon2id login, sessions, device
credentials, commit fence; `init-owner`/`reset-password` CLI; ADR 0009). M2-2
exists: `src/http/` (HTTPS-only `serve`, default-deny routing, session/CSRF/
Origin and device Basic guards, the `/dav` boundary, minimal device/session
page, PEM or generated self-signed certificate; ADR 0010). M2-3 exists:
`src/http/limit.rs` (login rate limits per source and global) and the log
checks (`tests/log_sites.rs`, binary log test); the M2 gate passed on Linux.
M3 is in progress (ADR 0011; owner chose an own WebDAV handler, not
dav-server, and persistent locks): M3-1 exists, reads fetch only the needed
rows with ranged gets and bounded read-ahead (`src/storage/pool/read.rs`).
M3-2 exists: persistent WebDAV locks bound to the creating credential
(`src/namespace/locks.rs`, migration 0007), the `Actor` every namespace change
is checked against (fence plus lock tokens), atomic replacement of
directories (`MoveMode::Replace`), server-side copy by re-encoding
(`src/storage/pool/copy.rs`), and ETags with `If-Match` preconditions.
M3-3 exists: the own WebDAV handler `src/http/dav/` (all methods, `If`
header, quick-xml, streamed GET bounded to 16 at once, PUT committed only
after the whole body; 501 without a data key; ADR 0011 section 3), tested
through the router and loopback TLS (`tests/dav.rs`). M3-4 exists: real
rclone v1.76.0 mount tests, 15 on Linux (`tests/mount.rs`) and 13 for the
Windows client with WinFsp against the server in WSL2 (`tests/mount/windows.rs`),
ignored unless `CLOUDE_POOL_RCLONE` / `CLOUDE_POOL_RCLONE_WINDOWS` are set;
changes refused when they name an entry in another case, a guard against
rclone's cleanup DELETE (`src/http/dav/failed.rs`), a lingering close for
refused uploads (`src/http/linger.rs`), and `add-local-account` (ADR 0011
section 4). The server's tests pass on Windows (owner run, 2026-12-09); no
mount against a server running on Windows yet. The M3 gate awaits the owner. The Python prototype has
been removed. The full admin UI, scheduled backups, mirrors, and providers
do not exist. Do not report them as working.

## Checks

Toolchain is pinned in `rust-toolchain.toml`; keep Cargo.lock under version control.

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo deny --locked check      # advisories, licenses, sources (deny.toml)
cargo audit                    # optional second RustSec check
```

Tools: cargo-deny 0.22.3 and cargo-audit 0.23.0 (`cargo install --locked`).
The first build needs network access for crates and a C compiler for the
bundled SQLite and aws-lc-sys (TLS). Tests use temporary local folders only. CI
(`.github/workflows/rust.yml`) targets Linux and Windows; it first ran when the
repository was pushed to its private GitHub remote (2026-12-08). Check the
Actions results before relying on them. The run of `e5ce75f` (M3-4) passed on
both: fmt, clippy `-D warnings`, and the tests on `ubuntu-latest` and
`windows-latest`, deny on Linux (owner report, 2026-12-09). The full test suite
also passed natively on the owner's Windows host; audit has only run on Linux.

## Requirements and implementation order

Read `docs/requirements.md` and the relevant part of `docs/roadmap.md`.
M1-M7 use local simulated accounts with the actual namespace/storage, auth,
WebDAV/mounts, admin UI, mirroring, failure, and recovery logic. Do not implement
real provider integrations or run live probes before M8 unless the owner
explicitly changes that roadmap. No live credentials in local tests.

One owner still requires login. Browser sessions and revocable per-device DAV
credentials are distinct; a mount credential never grants management access.
Directories, including empty ones, are real namespace objects. Browser and
mount share services. Mirror membership is inherited per directory/file;
desired membership, physical copies, and job status are separate state.
Hosts may have unequal account counts. Never resize from the smallest host
or co-locate different indexes to conceal insufficient accounts.

## Start of a session

Read `docs/handoff.md` first: current state, owner decisions, how the owner
works with the agent (commit only when asked, slice reports, decision
questions), the verification practice, and the next step (the owner's M3
gate decision, then M4).

## Read on demand

- `docs/architecture.md`: Cargo/module map and dependency direction.
- `docs/rust-implementation.md`: candidate crates, async ownership, DAV gates, checks.
- `docs/access-and-mounting.md`: auth, mounts, cache/durability boundaries.
- `docs/namespace-and-mirrors.md`: directory/admin behavior and safe retirement.
- `docs/failure-handling.md`: outage states, repair, reconciliation, and tests.
- `docs/decisions/`: accepted language and proposed detailed storage decisions.
- `docs/provider-probe.md`: late-stage, explicitly authorized experiments.

## Implementation and state boundaries

Preserve the previous version until replacement commits. Default ack requires
one SAME host complete for the whole version plus durable metadata. Count
verified distinct indexes. Retire only after surviving complete mirrors satisfy
the protection floor; policy changes and stale jobs cannot delete last sources.
A cached local mount write is not a server commit or a cloud durability receipt.

Keep buffers, queues, CPU work, transfers, and staging bounded. Use explicit
async finalization and tracked cancellation; Drop, task abort, and request
cancellation are not commits or rollbacks. Default to no unsafe application
code; do not evade ownership checks with blanket clones or shared mutexes.

Never read live secrets, send provider traffic, install third-party skills,
commit, push, or delete remote data without explicit authorization. Instructions
are not an enforced network/security sandbox. For authorized changes, add
behavior/failure tests, run actual focused/full checks, and report untested
platforms. The `/pool-change` skill provides plan, adapter, and review workflows.
