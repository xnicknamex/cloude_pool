# Rust implementation plan and integration gates

Language status: **Rust accepted by the owner; M1a, M1b, M2, M3 (gate accepted
2026-12-10), M4-0a, and M4-0b implemented (full checks on Linux; the test suite
also on Windows)** (selected toolchain and crates are recorded in ADR 0003 and
ADR 0004).
Hoster plugins: build-time Rust crates per ADR 0012 (owner decisions
2026-12-09 and 2026-12-10); the SDK, `PluginSet`, and the generic account
registry exist, external plugins and the deployment crate do not.
Basis: the supplied `cloudpool_rust_assessment.md` (research dated 2026-12-07),
the v2 plan, and the explicit Rust selection. This document turns that assessment
into implementation tasks; it is not a new source-code audit or a resolved build.
See [sources](sources.md) for the assessment's primary-source register.

## Contents

1. Decisions versus candidates
2. Dependency and toolchain gate
3. WebDAV integration gates
4. Metadata and recovery
5. Format and erasure coding
6. Runtime and resource discipline
7. Authentication and shared namespace
8. Commands after code exists
9. Evidence and milestone mapping

## 1. Decisions versus candidates

The language, one daemon, shared services, SQLite, and the provider-independent
M1-M7 sequence are fixed by the current plan. One Cargo package held through
M3-4; the owner accepted a two-package workspace (core plus backend SDK, ADR
0012 decision D1, 2026-12-10; implemented in M4-0a) and external plugin crates combined by a deployment crate (M7). The exact
crate versions/features and detailed file format are not selected by this ZIP.
Do not reopen the language comparison as the next task.

| Boundary | Planned direction / candidate | Required decision or evidence |
|---|---|---|
| Runtime and HTTP | **Selected (M2-2, ADR 0010):** Tokio 1.54.1 (+`net`, `signal`), axum 0.8.9 (`http1`, `tokio`, `form`), hyper 1.13.1 and hyper-util 0.1.21, HTTP/1.1 only | Connections, handshakes, header waits, form bodies, and request time bounded; tracked connection tasks and drain |
| Mount protocol | **Owner decision (2026-12-08, ADR 0011):** own WebDAV handler on axum, not dav-server; locks persistent in SQLite | DAV-1 to DAV-5 below as behavior gates for our handler; DAV-6 (a dav-server advisory) no longer applies |
| WebDAV XML and headers | **Selected (M3-3, ADR 0011 section 3; owner chose quick-xml):** quick-xml 0.42.0 (MIT, default features off; new in the lock, with memchr already present); percent-encoding 2.3.2 and httpdate 1.0.3 as direct dependencies (both already in the lock through hyper/url) | DOCTYPE refused, depth/element/body bounds, re-serialized lock owners; cargo deny/audit clean at M3-3 |
| Admin pages | **Selected (issue #4, owner chose server-rendered templates with one stylesheet and no scripts, 2026-12-21):** askama 0.16.1 (MIT OR Apache-2.0, default features off; `derive`, `std`). New in the lock: askama, askama_macros, askama_derive, askama_parser, winnow, rustc-hash | Templates checked at compile time, escaping by default; cargo deny clean at adoption |
| SQLite | Prefer SQLx SQLite | Short transactions, consistent snapshots, actual linked SQLite version |
| SQLite alternative | rusqlite behind a bounded database worker | Use instead if driver/backup evaluation warrants; do not casually mix both |
| Human passwords | **Selected (M2-1, ADR 0009):** argon2 0.6.0, Argon2id m=19 MiB t=2 p=1, at most 2 concurrent, refused beyond; rpassword 7.5.5 for no-echo prompts | rpassword's unsafe termios/console FFI reviewed; Windows prompt untested |
| Browser sessions | **Selected (M2-1, ADR 0009):** own SQLite session table (SHA-256 token hashes), not tower-sessions | Canonical authorization/revocation in transactional metadata; no in-memory session flags |
| TLS | **Selected (M2-2, ADR 0010):** rustls 0.23.48 with the aws-lc-rs provider (ring provider deprecated: no post-quantum key exchange), tokio-rustls 0.26.6, rcgen 0.14.12 for the generated self-signed certificate | aws-lc-sys native C/asm builds with the C compiler on Linux and with MSVC on Windows (owner run and CI, M3-4); ISC and BSD-3-Clause allowed globally (owner, 2026-12-08) |
| Framed AEAD | **Selected (ADR 0004):** aes-gcm 0.11.1, AES-256-GCM, HKDF-SHA256 per-version keys | Owner chose AES-256-GCM; no silent cipher replacement |
| Erasure coding | **Selected (ADR 0004):** reed-solomon-simd 3.1.0; reed-solomon-erasure rejected (unmaintained, advisories) | BSD-3-Clause first allowed for this crate only, then globally (owner, 2026-12-08, ADR 0010); binaries must carry its notice; NEON engine untested |
| Randomness and in-future concurrency | **Selected (M1b-4, ADR 0007):** getrandom 0.4.4 (version salts), futures-util 0.3.34 (bounded `buffer_unordered` transfers) | Both were already in the lock through sqlx/dev dependencies |
| Hoster plugins | **Owner decision (2026-12-09, ADR 0012):** build-time Rust crates from external repositories, combined by a deployment crate; proposed SDK crate `cloude_pool_backend` (tokio io-util and thiserror only) | No dynamic loading, WebAssembly, IPC, or catalogs. Compatibility is enforced by Cargo resolution and type identity (checked with scratch crates, ADR 0012 section 7). Plugins are trusted code. |
| Future provider HTTP | reqwest; possibly OpenDAL inside selected external plugins | M8 only; a plugin's own dependency, reviewed per deployment (`cargo deny` on the deployment); rustls users pick their crypto provider explicitly |

These are candidates/directions, not an installed or proven-compatible dependency
set. Keep libraries behind the module boundaries in [architecture](architecture.md).
Add only the dependencies needed by the current slice; no provider SDKs in M1-M7.

## 2. Dependency and toolchain gate

In M1a select an exact supported Rust toolchain from its official release
information, commit `rust-toolchain.toml`, create one actual Cargo package, and
generate/commit `Cargo.lock`. Record the supported edition and compiler baseline.
Do not invent a lockfile or pin a version solely from this research document.

Build on the chosen Linux and Windows targets. Record native toolchain/library
requirements, selected features, licenses, advisory status, and the actual SQLite
version. Check the resolved release source rather than assume `latest` docs or
an unreleased main branch describe the selected crate. Audit native and unsafe
dependencies even when application code forbids unsafe. A single executable is
not a guarantee that every target needs no native libraries/build tools.

The assessment reports version-specific DAV and SQLite advisory findings. Treat
them as dated evidence: verify current fixes when resolving dependencies, and
record the decision. Passing compilation does not complete mount, security, or
storage acceptance. See source groups R3-R5 in [sources](sources.md).

## 3. WebDAV integration gates

The assessment inspected dav-server v0.12.0 and compared relevant development
code. The findings below are source observations from that assessment, not tests
run by this revision and not assumptions about all later releases. The owner
then chose an own WebDAV handler instead (ADR 0011, 2026-12-08): DAV-1 to
DAV-5 remain behavior gates our handler must pass as regression tests before
M3 completes, and DAV-6 concerns only dav-server and no longer applies.
M3-3 added the regression tests (`tests/dav.rs`, ADR 0011 section 3); they
run against the handler through the router with local accounts, not against
real WebDAV clients.

| ID | Assessment finding | CloudPool integration requirement |
|---|---|---|
| DAV-1 | v0.12.0 PUT flushes before final received-length comparisons | Validate complete body/framing before publishing. Failed, interrupted, mismatched-length, or failed-finalization uploads preserve the old version and cannot return early success. |
| DAV-2 | Its GET path can zero-fill an empty read while advertised bytes remain | Pin immutable versions; reject unexpected EOF/corruption/unavailability. Terminate an already-started response on error, never fabricate zero bytes. |
| DAV-3 | Overwrite MOVE can delete destination before source rename; development rename_replace is not proof of released support | Use a shared atomic namespace replacement. Test failure between steps. Keep the prior destination if replacement fails. |
| DAV-4 | The example uses FakeLs rather than enforcing locks | Implement and test promised locks, ETags, conditionals, and restart semantics; admin writes honor the same locks. |
| DAV-5 | Filesystem error mapping has no direct temporary-unavailability outcome; generic failure becomes 500 | Map domain unavailability to the intended 503/retry behavior before headers where possible. Do not blanket-convert every internal error to 503. |
| DAV-6 | The assessment reports advisory GHSA-jj29-x8v4-w733 affecting 0.3.0-0.11.0, fixed in 0.12.0 | Recheck advisories and select a patched release; login is not a substitute for parsing/resource limits. |

Require an explicit asynchronous finalization/commit boundary. A generic flush,
Drop implementation, or request cancellation is not a durable commit/rollback.
Use a reviewed release, narrowly scoped patch, or adapter/handler change if the
library cannot express the contract. Record and test any carried patch. Do not
weaken last-copy, upload, lock, or error semantics to fit the library.

These are library integration gates within the Rust implementation, not a
provisional language-selection trial. Authentication is established in M2 before
mount endpoints in M3. All tests use local simulated storage and loopback TLS.

## 4. Metadata and recovery

Use a controlled write path, small read concurrency, and short SQL transactions.
SQLx 0.9.1 runs each migration in a transaction unless its first line is
`-- no-transaction`. `PRAGMA foreign_keys` cannot change inside a
transaction. A no-transaction migration's bookkeeping row is written after
the script, so such a script must be safe to run twice. The tested
procedure for rebuilding `accounts` is in ADR 0012 section 11.
Persist intent before external effects, verify results, then commit state. No
network transfer or slow coding operation runs inside a transaction. SQLx's async
interface uses worker threads for blocking SQLite; do not infer unlimited write
concurrency from an async method. SQLite WAL still has one writer at a time.

Keep the live metadata database outside the filesystem that depends on it. Use
an actual consistent snapshot mechanism, not a casual copy of the active main
database file. Recover namespace, empty directories, versions, mirror exclusions,
tombstones, and the separate key bootstrap. Restore invalidates old credentials.

The assessment notes SQLite's WAL-reset fixes in 3.51.3 and selected backports.
Verify that the actual linked build includes the fix when choosing dependencies;
a wrapper version alone is not proof. Test synchronization and restart semantics
rather than silently reducing durability for throughput. See R4 in [sources](sources.md).

## 5. Format and erasure coding

Resolve framing and algorithm details before declaring the format stable.
Encrypt bounded authenticated frames, then encode once and mirror identical
ciphertext shards. The language decision does not change the default 3+2 / 1+2
proposal, frame ordering, or distinct-account requirement. Hosts remain independent.

Compare both codec candidates with 3+2 and 1+2, short last stripes, small files,
degraded reads, concurrent memory budgets, and supported CPU targets. Large-layout
library benchmarks are not this application's performance. Review maintenance
status and corruption-detection requirements, not only speed claims.

Reject corrupt, duplicate-index, wrong-version, and wrong-identity input. Persist
codec/format identity, decoder-relevant parameters, ordering, padding, and true
lengths. Pin byte-exact fixtures for future upgrades; two Reed-Solomon libraries
are not assumed to produce interchangeable parity. Verify authentication before
exposing plaintext, including partial reads. A primitive audit does not audit
our encryption/encoding composition. See R5 in [sources](sources.md).

M1b tests include all ten three-of-five decode subsets for 3+2, all three one-of-
three cases for 1+2, empty files, exact ranges, unknown limits, and full object
overhead. A plaintext-only experiment is not the encrypted storage acceptance gate.

## 6. Runtime and resource discipline

Use typed IDs and explicit operation states. Keep auth, reachability, quota,
lifecycle, and copy integrity separate. Include unknown upload outcome in the
backend contract: lost replies do not establish success or failure.

Track spawned tasks and use cooperative cancellation, deadlines, durable job
state, and a shutdown sequence. The assessment notes that dropping a JoinHandle
detaches work and started spawn_blocking work cannot simply be aborted. Work in
bounded coding batches and never infer rollback from a cancelled request.

Budget active buffers, decoder workspace, queued bodies, outputs, caches, password
hashing, open files, transfers, and staging together. Separate CPU/blocking work
from the async network loop. Do not solve ownership errors using whole-file clones,
a detached task per operation, or blanket Arc<Mutex<_>> state. Avoid I/O while
holding a mutex or SQL transaction. Review any unavoidable lock boundary explicitly.

Default to `#![forbid(unsafe_code)]` in application crates once created. This does
not audit dependencies or prove storage invariants. Test generation fences,
source pins, ambiguous outcomes, retries, revocation races, concurrent removal,
and process termination at state boundaries. See R1/R2 in [sources](sources.md).

## 7. Authentication and shared namespace

Implement the existing [access specification](access-and-mounting.md), not a new
authentication model. Keep device read-only/read-write credentials separate from
owner browser sessions. Enforce every DAV method, both MOVE/COPY paths, CSRF,
TLS, and final-commit revocation. No mount credential administers hosts or policy.

Do not put authoritative revocation/permissions in mutable session flags. The
assessment highlights concurrent session-update behavior; keep canonical state
in transactional metadata and test concurrent requests. Bound password-hash work.

Admin and DAV use the same persistent directories, immutable version reads,
atomic replacements, lock checks, inherited policies, and safe source-preserving
moves. Show actual placements and directory aggregates separately from desired
targets and readable/complete status. A Rust WebDAV crate does not itself certify
Linux/Windows client compatibility or client-cache durability.

## 8. Commands after code exists

**These commands run against the workspace** (the core and the backend SDK
since M4-0a, ADR 0012; release build not yet part of CI). At the root of a
workspace with a root package, commands without `--workspace` cover only
the root package:

```bash
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings   # the SDK without features
cargo test --locked --workspace --all-targets
cargo deny --locked --workspace check
cargo build --locked --release
```

Run focused tests first, then the full applicable suite. Add target/feature-matrix
checks deliberately rather than enabling mutually incompatible features blindly.
Install/pin auxiliary advisory and license tooling before invoking it; record
actual results, network requirements, and unresolved advisories. Do not claim
those tools are bundled here. Add property tests, format/path fuzzing, and small
concurrency model tests where useful, not as a proof of the whole filesystem.

`--locked` prevents changing dependency resolution; it is not a network sandbox.
Use `--offline` only after required dependencies are cached. Restrict runtime test
networking separately: loopback for HTTP/TLS/mount tests, no provider endpoints.
A test skipped for lack of Windows/FUSE/WinFsp is not
a passing mount test. See R1/R6 in [sources](sources.md).

## 9. Evidence and milestone mapping

| Phase | Rust-specific acceptance evidence |
|---|---|
| M1a | Package/toolchain/lockfile, namespace constraints, migration/restart/snapshot smoke tests |
| M1b | Exact-byte format fixtures, complete decode sets, real local data plane, bounded resources, crash/restore |
| M2 | Owner/session/device enforcement, revocation fences, bounded password work |
| M3 | All DAV gates, real locks, protocol/error mapping, actual Linux/Windows mounts |
| M4-0 | SDK workspace, plugin descriptor and `PluginSet`, generic registry (migration 0008), per-account availability; all existing tests unchanged |
| M4-M6 | Shared browser/mount services, unequal hosts, policy/failure races, safe cleanup, plugin availability in the health model |
| M7 | Integrated offline acceptance, release-mode measurements, target builds, dependency/security review, external plugin composition with synthetic plugins |
| M8-M9 | Approved real provider plugins in external repositories, probes, repeat acceptance with synthetic data, deployment rebuild drill |

No Rust compile, integration test, mount, benchmark, dependency audit, or cloud
experiment is claimed by this document. The [verification record](verification.md)
separates checks actually run for this documentation revision from future gates.
