# Offline-first roadmap

Status: revised plan; M0 and M1a are delivered (M1a evidence in
[verification](verification.md)). M1b is in progress: slices M1b-1 (storage
format, ADR 0004), M1b-2 (accounts and backends, ADR 0005), M1b-3
(placement and reservations, ADR 0006), M1b-4 (write/read path, ADR 0007),
and M1b-5 (key storage, backup/restore, ADR 0008) are implemented. M2 is
implemented: M2-1 (owner, sessions, device credentials, commit fence; ADR
0009), M2-2 (HTTPS service, authentication boundaries; ADR 0010), and M2-3
(login rate limits, log check, gate; ADR 0010), with the M2 gate recorded in
[verification](verification.md) for Linux only. M3 is complete (ADR
0011; the owner accepted its gate on 2026-12-10): M3-1 (row-granular streaming reads), M3-2 (namespace operations
and persistent locks), and M3-3 (the WebDAV handler) are implemented; M3-4
(rclone mounts, the gate) is implemented with Linux and Windows clients,
and the server's tests pass on Windows; M3-5 (atomic preconditions, stall
limits) is implemented, with its tests passing on Linux and Windows. M4-0a
(backend SDK, plugin set, CLI in the library; ADR 0012) is implemented on
Linux. A phase's written test cases are not
execution evidence. Real cloud use is deliberately late.

**Hoster plugins (owner decisions 2026-12-09, [ADR 0012](decisions/0012-hoster-plugins.md)).**
- Real hosters will be build-time Rust plugins from external repositories.
  A deployment crate combines them with the core; the core never changes
  for a new hoster.
- Two slices, M4-0a and M4-0b, establish the boundary before the M4 UI.
- M7 verifies external composition with synthetic plugins; M8 builds real
  plugins outside this repository.
- M4-0a (the SDK, the plugin set, the CLI in the library) and M4-0b (the
  generic registry and availability) are implemented; everything after
  them is not.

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

**M1a: Rust foundation and namespace (delivered 2026-12-07; verified on Linux
only. Windows verification deferred by the owner; it remains an open gate item).** Establish one Cargo package with a library and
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

**M1b: format and local data plane (in progress; M1b-1 format delivered
2026-12-07, M1b-2 accounts/backends, M1b-3 placement/reservations, and
M1b-4 write/read path and M1b-5 keys/backup/restore 2026-12-08, verified on
Linux x86_64 only).** Resolve storage-format details; implement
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

Slices: M2-1 auth core library and CLI (implemented 2026-12-08, ADR 0009);
M2-2 HTTP/TLS shell with default-deny routing, session/CSRF/Origin and
device Basic middleware, PEM or generated self-signed certificates (owner
choice; implemented 2026-12-08, ADR 0010); M2-3 login rate limits,
secret-free logging check, and the gate (implemented 2026-12-08, ADR 0010
sections 8-9).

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

**Complete: gate accepted by the owner on 2026-12-10.** The evidence is in
[verification](verification.md). The accepted limits are in ADR 0011
sections 3-5 and [access and mounting](access-and-mounting.md) section 6.

Supported for M3:
- rclone on Linux (FUSE);
- rclone on Windows 11 (WinFsp), against a server on Linux.

Not covered by the acceptance:
- a mount against a server running on Windows;
- other WebDAV clients;
- aarch64.

Wire a DAV adapter to the real namespace/data plane. Cover GET/HEAD/ranges,
PUT, MKCOL, PROPFIND, MOVE, COPY, DELETE, supported properties, and LOCK/UNLOCK
semantics. Authenticate even discovery/listing methods and both MOVE/COPY paths.
Handle ETags/conditional writes and the lock behavior shared with browser actions.

Slices (ADR 0011): M3-1 row-granular streaming reads (implemented
2026-12-08); M3-2 namespace operations and persistent locks (implemented
2026-12-08); M3-3 the own
WebDAV handler (owner decision: not dav-server; implemented 2026-12-08 with
DAV-1 to DAV-5 as regression tests); M3-4 rclone mounts and the gate
(implemented 2026-12-09: 15 rclone gate tests on Linux, 13 with the
Windows client against the server in WSL2; the server's tests also pass
on Windows); M3-5 follow-up (implemented 2026-12-10; server tests pass on Linux and
Windows:
`If-Match` and `If` ETag conditions pinned into DELETE, MOVE, and COPY;
limits for stalled bodies, stalled downloads, and the read-slot wait;
ADR 0011 section 5).

Before wiring DAV GET, replace whole-stripe reads with row-granular streaming
reads (ADR 0007 section 5; done in M3-1). The M1b-4 read path downloads k whole shard objects
per touched stripe (about 96 MiB at the default 3+2 geometry) into staging
before the first byte and does not overlap stripes. Instead:
- fetch each shard's header and only the 64 KiB rows covering the requested
  range, using ranged backend gets;
- hold rows in a bounded memory buffer, not staging files;
- read ahead a bounded number of rows/stripes so hoster downloads overlap
  sending to the client;
- keep frame authentication before any plaintext is sent and the existing
  shard attribution and replacement.

Data still flows hoster -> server -> client: keys and decoding stay on the
server, and devices get neither keys nor provider credentials.

Test rclone mounts on Linux and Windows with local simulated hosts and a trusted
local test TLS certificate. Test nested/empty directories, edit/save via temporary
files and rename, concurrent clients, Unicode/name rules, large files, cancellation,
reconnect, credential revocation, and read-only access. Specify restart lock
semantics and verify explicit async finalization/commit error propagation.

Gate: supported OS/client matrix has actual evidence. A small range read
transfers about k rows plus headers, not whole stripes; time to first byte does
not grow with stripe size; read-ahead and buffers stay within configured
bounds; a large sequential read overlaps download and send; and every M1b-4
read test still passes. Distinguish application
close/client write-back from server commit. Cached plaintext and pending writes
survive or fail according to documented client behavior, not an assumed fsync
contract. No real provider is needed for these tests.

Rust DAV integration must pass DAV-1 through DAV-5 in
[Rust implementation](rust-implementation.md): explicit verified upload
finalization, no fabricated zero-fill on short reads, atomic overwrite-MOVE,
real locks shared with the admin, and correct availability errors. DAV-6 (a
reviewed patched dav-server release) no longer applies: the owner chose an
own handler (ADR 0011).

## M4-0 - Backend plugin boundary (before the M4 UI; implemented)

See [ADR 0012](decisions/0012-hoster-plugins.md) sections 5-14 and 18
(revision 2 answers an independent code review).
These slices bring no provider code, no live traffic, and no change to
the storage format.

**M4-0a: SDK and composition.**
- Make a two-package workspace (core plus the dedicated
  `cloude_pool_backend` SDK, an owner decision) and move the existing
  contract types into the SDK unchanged. Then:
  - a public `ListCursor` constructor and range/list helpers;
  - `#[non_exhaustive]` where the types will grow.
- Separate the outcome guarantees (ADR 0012 section 6.2):
  - add `read_after_write` and `settled_put_absence`;
  - put reconciliation uses settled absence, not `consistent_listing`;
  - localdisk claims all three, so its behavior is unchanged.
- Fix localdisk returning `Io` after an object is already published
  (the directory fsync after the link); it must be `UnknownOutcome`.
- Add the plugin descriptor and factory (`PluginInfo`, `BackendPlugin`)
  and `PluginSet`, which checks id grammar and rejects duplicates.
- Make localdisk the built-in plugin `localdisk`.
- Move the CLI into `cloude_pool::cli::run(plugins)`; the core binary
  passes only the built-ins.
- Turn `tests/backend.rs`'s contract into the SDK's capability-aware suite.

Gate:
- every existing test passes with only import changes;
- an ambiguous put on a backend without settled absence stays unknown;
- an error after publication is never recorded as absent;
- duplicate and invalid ids are rejected;
- the full gate with `--workspace` passes on Linux and Windows CI.

M4-0a result (2026-12-10, `docs/verification.md`): the gate passes on Linux.
Two existing test files changed beyond imports: `tests/placement.rs`
builds `Quota` and `Capabilities` with constructors (they are
`#[non_exhaustive]` now), and `tests/backend.rs`'s contract function became
the SDK suite, with the localdisk-only checks kept as their own test. CI
of `397780a` (M4-0a with its follow-up) passed on Linux and Windows.

From M4-0b on, progress is tracked in the GitHub milestone M4 (issues
#1-#9); this document keeps scope and gates.

**M4-0b: generic registry and availability.**
- Migration 0008 (ADR 0012 section 11):
  - a `-- no-transaction` rebuild of `accounts` that only relaxes the
    backend CHECK: foreign keys off, the cross-table trigger dropped and
    recreated, the AUTOINCREMENT high-water mark preserved, a
    foreign-key guard, and safe to run twice;
  - new tables `account_storage` (immutable storage identity, layout,
    provider account confirmed once) and `account_settings`;
  - localdisk rows, columns, ids, and root protections are unchanged.
- An unknown plugin id is no longer "corrupt".
- Storage identity and provider account are unique pool-wide; an account
  is placed only after its provider identity is confirmed (owner
  decision D6, accepted).
- Accounts are opened one by one, with a reason for each unavailable one
  (plugin missing, plugin disabled, open failed, layout unsupported). One
  bad account no longer aborts `serve`.
- Add the `serve --plugins` allowlist and `cloude_pool plugins`.
- New accounts and changed settings take effect at the next start (owner
  decision D5, a temporary measure that the M6 shared registry
  replaces). Lifecycle toggles act at once, as today, and disabled
  accounts stay readable and cleanable.
- Add a test-only second plugin in `tests/common`.

Gate:
- migrating a populated 0007 database keeps ids, the AUTOINCREMENT mark,
  foreign keys, index and trigger texts, and trigger behavior;
- the migration survives a re-run, an injected failure, and an orphan
  reference (the guard trips);
- a pre-0008 checkpoint restores with the new binary;
- a start without a plugin differs from a start with it only in cleanup
  that stays pending on the affected accounts. Legitimate recovery still
  runs: staged versions are abandoned and reservations released, except
  for objects that could not be deleted yet. The
  reason is reported, reads are served by other hosts, and nothing is
  placed on those accounts;
- starting with the plugin again reopens the same accounts, and pending
  cleanup resumes;
- unavailable never becomes `NotFound` or absent.

## M4 - Authenticated admin directory browser and visibility

Build the directory/file tree, breadcrumbs, creation/rename/delete actions through
shared services, and file/version detail views. Show per-host and per-account
placements, shard indexes, verified bytes, missing/unavailable status, backlogs,
last verification times, and protection level. Directory summaries aggregate
children and distinguish empty namespaces from file-content coverage.

Add the backup settings page over the M1b-5 service (ADR 0008): backups off,
a local directory, chosen hosts/accounts, or both; retention; "back up now";
the last checkpoints with per-destination status and failures; and a
schedule run by the daemon. Show the recovery-point age, and keep restore an
offline CLI operation into an empty state directory.

Add host and account administration that is plugin-aware
([ADR 0012](decisions/0012-hoster-plugins.md) section 15):
- forms rendered from each compiled plugin's configuration descriptor,
  with no provider-specific code in the core;
- create hosts with the plugin's failure-domain hint;
- add accounts after validation, without network access;
- enable or disable accounts;
- show each account's plugin, layout, and precise availability reason;
- an explicit "check account" action.

Installing a plugin creates no account and sends no traffic.
`add-local-account` stays as a CLI.

Gate: browser and mount observe the same tree; safe pagination and escaped file
names; counters handle partial/degraded/blocked mirrors; no full-tree unbounded
responses; owner login required; mount credentials cannot use admin actions.
The UI may show pending controls before M5 but must not claim they work.
Backup settings changed in the page are what the next checkpoint uses; a
scheduled run that cannot reach a destination is reported, not silent.

## M5 - Mirror policies and safe admin actions

Implement include/exclude/inherit policies, policy generations, root host defaults,
per-file overrides, directory previews, durable reconciliation jobs, Start
mirroring / Repair missing copy / Remove host, and progress/cancel/retry.
Directory changes preserve explicit descendant overrides by default. A separate
explicit recursive mode can reset them after a preview.

Gate: backfill existing content, new-child inheritance, unequal counts, offline/full
host blocking, inherited moves, duplicate action submissions, cancellation,
policy changes during uploads, concurrent removals, stale job fencing, and restart
all converge safely. Mirror policies name hosts, never plugins: a host
whose accounts lack their plugin keeps its desired membership. Deleting the last safe mirror is rejected; a removed target
is not recreated by the background reconciler. File deletion and mirror removal
are different operations. All tests run on local simulated hosts.

## M6 - Account and host outages, repair, and reclamation

Implement the failure model in [failure-handling](failure-handling.md): authentication
expiry, whole-host outages, rate limits, full/unknown quota, missing/corrupt shards,
drain, explicit permanent loss, outage grace/review, restoration, audit, and alerts.
Use a fake clock for retry/grace tests. Implement copy-before-reconstruct repair,
source pinning, safe GC, tombstones, scrub, and recoverable queued deletion.

Fold the plugin availability reasons of M4-0b into the health model:
- a missing or disabled plugin is a configuration state;
- it causes no retry or backoff storm and no automatic long-outage repair;
- it is never loss evidence;
- the owner may still start repair explicitly.

Also from ADR 0012 (sections 6.2, 12, and 13):
- **Deadlines.** Enforce an outer deadline on every backend operation;
  a timed-out put is an unknown outcome.
- **Shared account-backend registry.** It ends the restart-based
  activation of M4-0b (D5): new accounts, settings, credentials, and
  reconnections apply while the daemon runs, and in-flight operations
  keep the instance they started with.
- **Credential handle.** Generation-checked `replace` for rotated
  tokens, encrypted `account_secrets`, the `Secret` field kind, and
  refusal of a credential for another provider account.
- Secrets are encrypted in the metadata database (decision D3).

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

Verify external plugin composition with synthetic plugins only (ADR 0012
sections 9 and 19):
- two fixture plugin crates outside the workspace, one by path and one
  from a local `file://` git repository, built into one deployment binary;
- duplicate ids rejected;
- an incompatible SDK version fails at resolution, and a second SDK copy
  fails to compile;
- removing and re-adding a plugin in the build keeps all state;
- `cargo deny` runs on the deployment with an explicit source allowlist;
- resolution is reproducible from the committed lockfile;
- the core repository is unchanged by adding a plugin.

All of it runs on Linux and Windows. Reconsider a deployment tool only if
these tests show friction.

Gate: documented supported environments, all failures actionable, reproducible
backup/recovery, no claimed durability from unflushed client caches, and no open
critical data-loss/access-control defects. Mark untested platforms incomplete.

## M8 - Real provider feasibility, adapters, and bounded probes (late)

Now check permitted account use and official APIs for chosen candidates. Implement
one provider plugin at a time in an external repository, against the SDK
contract (ADR 0012), using offline HTTP fixtures and the SDK contract suite
first. Standardize interactive authentication flows only now, with a real
provider to validate them, and decide SDK distribution (ADR 0012 D2) before
any third-party plugin. Add the generic Rust probe (core, runs against any
compiled plugin) and its owned-run manifest/budgets. Obtain explicit
authorization for each live experiment; use dedicated accounts and synthetic data.

Gate: low-volume put/list/get/range/delete, token refresh, quota lag, stale and
paginated listings, ambiguous outcomes, rate limits, and targeted cleanup.
Larger probes require separate limits. Reject unsuitable providers rather than
silently weakening the stored format, security, or protection promises.

## M9 - Real-cloud acceptance and deployment

Repeat applicable M3-M7 scenarios against approved real providers using disposable
data. Test real reauthentication, bandwidth/quota behavior, correlated outages,
mirror removal cleanup, and a clean-machine restore, including rebuilding
the server from the deployment project and archived plugin sources. Verify monitoring and backup
operation in the intended deployment. Only then consider valuable data.

Gate: explicit provider capability evidence, actual mount compatibility, tested
recovery point/restore process, protected credentials, operational budgets, and
clearly stated guarantees. No synthetic failure test proves physical cloud
persistence or provider independence.
