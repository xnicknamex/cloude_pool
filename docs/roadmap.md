# Offline-first roadmap

Status: revised plan; M0 and M1a are delivered (M1a evidence in
[verification](verification.md)). M1b onward is not started. A phase's written test cases are not
execution evidence. Real cloud use is deliberately late.

## Phase boundary

**M1-M7 require no cloud accounts, live credentials, real provider SDKs, or cloud
uploads.** Use temporary localdisk accounts, deterministic fault injection, real
SQLite, and local HTTP/TLS endpoints. Loopback mount traffic is allowed; storage
provider traffic is not. Dependencies can be fetched for development, but CI
runtime integration tests must block unintended external network access.

All locally testable functionality and acceptance gates come before M8. An
optional documentation-only provider shortlist is not on the critical path and
must not displace this work. Local success does not prove a candidate provider
is viable; M8 may require interface/tuning changes without weakening invariants.

## M0 - Revised plan and reference baseline (delivered)

Deliver standalone Claude instructions, the accepted Rust language decision,
Cargo target layout, and Rust integration gates alongside the existing auth/mount,
namespace/mirror, and failure specifications. (The isolated Python adapter was
later removed at the owner's request on 2026-12-07; see ADR 0003.)
Validation evidence is recorded separately in [verification](verification.md).

## M1 - Rust foundations and durable local filesystem

**M1a: Rust foundation and namespace (delivered 2026-12-07; Linux-verified;
Windows CI not yet run).** Establish one Cargo package with a library and
daemon binary, a pinned supported toolchain, generated/committed Cargo.lock,
validated local configuration, SQLite migrations, and namespace operations.
Use the actual repository identity, not an invented deployment or clone URL.
Implement typed inode/version IDs, create/list/stat/mkdir/rename/delete, empty
directories, parent/child constraints, path validation, atomic replacement, and
restart tests. Create a namespace migration/snapshot-restore smoke test. Resolve
only the dependencies this slice uses, record the linked SQLite version/native
requirements, and add formatting, Clippy, locked tests, and target CI with code.
Do not scaffold future modules. No network server or provider is needed here.
Rust is selected; this is not another language-comparison task. See
[Rust implementation](rust-implementation.md) for dependency and tooling gates.

**M1b: format and local data plane.** Resolve storage-format details; implement
localdisk, faulty-account test wrapper, framed encryption, fixed encoding,
per-host placement/reservations, staged versions, exact reads/ranges, durable
commit, idempotent upload intent, and backup/restore. Use two or three local
host groups with different account counts, initially 5/8/13. Include 0/1/2/3/4
account fixtures to test unsupported layouts and small-file behavior.

Gate: exact-byte round trips including empty files, correct empty-directory
persistence, all ten three-of-five subsets for 3+2 and all three one-of-three
subsets for 1+2, stable decoder fixtures, auth-tag/identity rejection, safe overwrite,
crash/restart at commit boundaries, bounded staging, and restore without the
working database/keyfile using documented bootstrap material. A plaintext-only
spike is not completion of the encrypted data-plane gate.

## M2 - Authentication before network exposure

Implement local owner bootstrap/reset, password hashing, browser sessions, CSRF,
rate limits, logout/revocation, and scoped per-device mount credentials. Keep
owner auth, provider auth, and encryption keys separate. Add TLS configuration;
fail closed for insecure non-loopback serving. Establish management and DAV
middleware before wiring protected handlers.

Gate: unauthenticated callers cannot list or read data or placements; invalid,
expired, revoked, and read-only device credentials behave correctly; device
credentials never administer hosts or credentials; cookie mutation routes reject
CSRF. Test restore revocation and no secret-bearing logs.

## M3 - Authenticated WebDAV and mounts, still entirely local

Wire a DAV adapter to the real namespace/data plane. Cover GET/HEAD/ranges,
PUT, MKCOL, PROPFIND, MOVE, COPY, DELETE, supported properties, and LOCK/UNLOCK
semantics. Authenticate even discovery/listing methods and both MOVE/COPY paths.
Handle ETags/conditional writes and the lock behavior shared with browser actions.

Test rclone mounts on Linux and Windows with local simulated hosts and a trusted
local test TLS certificate. Test nested/empty directories, edit/save via temporary
files and rename, concurrent clients, Unicode/name rules, large files, cancellation,
reconnect, credential revocation, and read-only access. Specify restart lock
semantics and verify explicit async finalization/commit error propagation.

Gate: supported OS/client matrix has actual evidence. Distinguish application
close/client write-back from server commit. Cached plaintext and pending writes
survive or fail according to documented client behavior, not an assumed fsync
contract. No real provider is needed for these tests.

Rust DAV integration must pass DAV-1 through DAV-6 in
[Rust implementation](rust-implementation.md): explicit verified upload
finalization, no fabricated zero-fill on short reads, atomic overwrite-MOVE,
real locks shared with the admin, correct availability errors, and a reviewed
patched dependency. Test against the selected release, not its development
branch. A necessary narrow patch must be documented and regression-tested.

## M4 - Authenticated admin directory browser and visibility

Build the directory/file tree, breadcrumbs, creation/rename/delete actions through
shared services, and file/version detail views. Show per-host and per-account
placements, shard indexes, verified bytes, missing/unavailable status, backlogs,
last verification times, and protection level. Directory summaries aggregate
children and distinguish empty namespaces from file-content coverage.

Gate: browser and mount observe the same tree; safe pagination and escaped file
names; counters handle partial/degraded/blocked mirrors; no full-tree unbounded
responses; owner login required; mount credentials cannot use admin actions.
The UI may show pending controls before M5 but must not claim they work.

## M5 - Mirror policies and safe admin actions

Implement include/exclude/inherit policies, policy generations, root host defaults,
per-file overrides, directory previews, durable reconciliation jobs, Start
mirroring / Repair missing copy / Remove host, and progress/cancel/retry.
Directory changes preserve explicit descendant overrides by default. A separate
explicit recursive mode can reset them after a preview.

Gate: backfill existing content, new-child inheritance, unequal counts, offline/full
host blocking, inherited moves, duplicate action submissions, cancellation,
policy changes during uploads, concurrent removals, stale job fencing, and restart
all converge safely. Deleting the last safe mirror is rejected; a removed target
is not recreated by the background reconciler. File deletion and mirror removal
are different operations. All tests run on local simulated hosts.

## M6 - Account and host outages, repair, and reclamation

Implement the failure model in [failure-handling](failure-handling.md): authentication
expiry, whole-host outages, rate limits, full/unknown quota, missing/corrupt shards,
drain, explicit permanent loss, outage grace/review, restoration, audit, and alerts.
Use a fake clock for retry/grace tests. Implement copy-before-reconstruct repair,
source pinning, safe GC, tombstones, scrub, and recoverable queued deletion.

Gate: two-account failure tolerance under a complete distinct-account 3+2 layout;
whole-host survival only where another usable mirror exists; fail correctly with
fewer than k unique healthy indexes; no silent data corruption; no infinite retries
or rebuild storm; reappearing stale accounts do not resurrect deleted data.

## M7 - Full offline acceptance, recovery, and performance

Run the complete scenario matrix together: authenticated UI + Linux/Windows
mounts + real namespace/storage + unequal local hosts + forced outages + mirror
policy edits + process kills + restore to a fresh state directory. Include
concurrent policy/deletion races and revoked/compromised credentials.

Measure bounded memory/staging, small-file load, range latency, coding throughput,
slow accounts, disk-full behavior, and restart/shutdown using release-mode
builds. Verify tracked task cancellation and CPU/decoder/password-work budgets.
Review the actual lockfile, toolchain/native dependencies, licenses, advisories,
and supported-target builds. Establish reproducible format fixtures, release
packaging, structured redacted logs,
and health/metrics without secrets. Finish locally testable admin features and
security tests before introducing providers.

Gate: documented supported environments, all failures actionable, reproducible
backup/recovery, no claimed durability from unflushed client caches, and no open
critical data-loss/access-control defects. Mark untested platforms incomplete.

## M8 - Real provider feasibility, adapters, and bounded probes (late)

Now check permitted account use and official APIs for chosen candidates. Implement
one adapter at a time behind the established contract, using offline HTTP fixtures
first. Add the Rust probe and its owned-run manifest/budgets. Obtain explicit
authorization for each live experiment; use dedicated accounts and synthetic data.

Gate: low-volume put/list/get/range/delete, token refresh, quota lag, stale and
paginated listings, ambiguous outcomes, rate limits, and targeted cleanup.
Larger probes require separate limits. Reject unsuitable providers rather than
silently weakening the stored format, security, or protection promises.

## M9 - Real-cloud acceptance and deployment

Repeat applicable M3-M7 scenarios against approved real providers using disposable
data. Test real reauthentication, bandwidth/quota behavior, correlated outages,
mirror removal cleanup, and a clean-machine restore. Verify monitoring and backup
operation in the intended deployment. Only then consider valuable data.

Gate: explicit provider capability evidence, actual mount compatibility, tested
recovery point/restore process, protected credentials, operational budgets, and
clearly stated guarantees. No synthetic failure test proves physical cloud
persistence or provider independence.
