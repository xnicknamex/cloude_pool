# ADR 0002 - Rust as the production implementation language

Status: **accepted by the owner; implementation not started**.
Updated: 2026-12-07. The owner explicitly chose Rust after the detailed Rust
assessment. This decision supersedes the earlier Go target; language selection
is no longer conditional on a comparison trial. Dependency, protocol, and
correctness gates still have to pass before shipping.

**Amended in part by [ADR 0012](0012-hoster-plugins.md) (2026-12-09).**
- Still valid: one daemon process; and one core package (library plus
  daemon binary) through M3-4.
- Accepted by the owner (decision D1 in ADR 0012, 2026-12-10): the core
  repository becomes a two-package workspace, the core plus a narrow
  backend SDK crate. It is implemented in M4-0a.
- Owner decision: hoster plugins are separate Rust crates in external
  repositories, combined with the core by a deployment crate at build time.
- The single-process runtime and the rest of this decision are unchanged.

## Decision

Build the whole daemon in Rust: one Cargo package with a library and daemon
binary, one process, SQLite, bounded background work, and embedded admin assets.
Use the same application services for mounted and browser access. Do not start
with a multi-crate framework, a second backend language, or a Python sidecar.
Retain the Python adapter and tests only as isolated reference material.
(Superseded 2026-12-07: the owner asked to remove the prototype; see ADR 0003.)

Use Tokio and Axum/Tower as the planned async/HTTP direction. Prefer SQLx SQLite
for initial database integration; a bounded rusqlite worker is an evaluated
alternative if snapshot/control needs warrant it. Investigate dav-server through
the explicit integration gates, not as a ready-made durability layer. Exact
versions, features, the database driver, crypto framing, and codec selection
remain implementation decisions. See [Rust implementation](../rust-implementation.md).

## Rationale and limits

The project combines concurrent transfers, long-running repair, cancellation,
immutable file versions, and durable state transitions. Rust ownership and typed
interfaces fit these responsibilities: make buffer lifetimes and thread-sharing
constraints explicit, and avoid interchangeable host/account/version identifiers.
The assessment identified libraries for the whole daemon, not only a codec.
Primary-source provenance is recorded in [sources](../sources.md).

This is the owner's language decision and an engineering rationale, not a
measured speedup over Go, Python, or Zig. No comparative application benchmark
or compiled Rust dependency set exists. The compiler does not prove last-copy
safety, correct nonces, remote persistence, job idempotency, or crash recovery.
Those require explicit protocols, database constraints, failure tests, and review.

## Consequences

Pin a supported toolchain and the resolved dependency set when M1a starts.
Commit Cargo.lock. Review exact crate APIs, features, licenses, advisories, native
build requirements, and the actual SQLite version used on each target. Do not
copy moving `latest` documentation as if it were the locked API.

Use bounded streams and staging rather than whole-file allocations. Separate
CPU-intensive coding/password hashing from network event-loop work. Track tasks,
cooperate on cancellation, and preserve durable job intent. Neither dropping a
future nor aborting a task is a storage transaction. Default to forbidding unsafe
in application code; dependencies can still contain unsafe code and C interfaces.

An embedded single-daemon deployment is the goal. SQLite and the TLS crypto
provider may introduce native toolchain/library requirements. Test Linux and
Windows builds rather than promise universal static binaries or cross-compilation.

Carry the DAV upload-finalization, unexpected-EOF, atomic replacement, real-lock,
and error-mapping checks into M3. Patch or replace a narrow integration if needed;
do not weaken storage semantics to fit a library. Review security advisories at
selection time. Rust selection does not pre-approve any particular crate version.

## Unchanged requirements

Keep M1-M7 provider-independent and real providers/probes at M8. Keep one owner
with browser login and revocable mount credentials, real directories, admin
placement visibility, inherited per-path mirror control, unequal account counts,
same-host commit, and safe account-failure recovery. Language selection changes
neither the acknowledgement contract nor the proposed 3+2 / 1+2 layouts.

The choice of Rust does not select a new cipher. The earlier AES-GCM direction
and the assessment's XChaCha20-Poly1305 candidate need an explicit format decision,
nonce/key plan, authenticated framing, and byte-exact fixtures before adoption.

## Delivery boundary

This revision updates documents, Claude rules/skill, and ignore patterns. It
contains no Cargo manifest, Rust implementation, fake lockfile, or empty module
tree. The next task is the bounded M1a Rust namespace foundation. Translate useful
prototype test cases, not its buffered interface or unclear limit semantics.
