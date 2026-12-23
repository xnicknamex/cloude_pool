# Rust architecture and target layout

Status: target design; M1a, M1b, M2, and M3 (M3-1 to M3-5) implemented; the
M3 gate was accepted by the owner on 2026-12-10. Of the hoster plugin
architecture of [ADR 0012](decisions/0012-hoster-plugins.md), M4-0a (SDK,
`PluginSet`, localdisk as the built-in plugin) and M4-0b (generic account
registry) are implemented; the deployment crate and external plugins are not.
Rust is accepted in
[ADR 0002](decisions/0002-language.md). The Cargo package, metadata store, and
namespace exist (see [ADR 0003](decisions/0003-namespace-foundation.md)), as does
the pure storage format (see [ADR 0004](decisions/0004-storage-format.md)), and
the host/account registry with the backend contract, localdisk, and fault
wrapper (see [ADR 0005](decisions/0005-accounts-and-backends.md)), and
per-host placement with the capacity ledger (see
[ADR 0006](decisions/0006-placement-and-reservations.md)), and the content
write/read path (see [ADR 0007](decisions/0007-write-read-path.md)), and key
storage with metadata backup/restore (see
[ADR 0008](decisions/0008-keys-and-backups.md)), and the auth core (see
[ADR 0009](decisions/0009-owner-auth-and-devices.md)), and the HTTPS service
with its authentication boundaries (see
[ADR 0010](decisions/0010-https-service.md)), and the WebDAV handler with
persistent locks (see [ADR 0011](decisions/0011-webdav-and-mounts.md));
everything else below is planned. Create modules with their first working behavior and
tests, not as an empty scaffold.

## Contents

1. One daemon and one state store
2. Target layout
3. Dependency boundaries
4. Account/backend contract
5. Persistent data responsibilities
6. Concurrency and resource ownership
7. Packaging and verification

## 1. One daemon and one state store

Run one daemon process with one SQLite database,
a bounded persistent job runner, and one HTTP service on Tokio + Axum/Tower.
WebDAV is an own handler over the logical filesystem and lock/commit semantics
(owner decision, ADR 0011; dav-server was evaluated and not chosen).
Authenticate all DAV methods. Embed a small admin UI rather than add another
runtime or frontend service.

Packages ([ADR 0012](decisions/0012-hoster-plugins.md), decision D1,
2026-12-10):
- **Now (M4-0a):** a two-package workspace: `cloude_pool` (library plus
  daemon binary) and the narrow `cloude_pool_backend` SDK in `backend/`.
- **Later (M7, M8):** hoster plugins are separate crates in external
  repositories, and an operator-owned deployment crate depends on the core
  and the selected plugins and produces the one server executable.

Still one process, with no runtime plugin loading. Library/version selection and integration gates are
in [Rust implementation](rust-implementation.md); availability is not validation.

## 2. Target layout

Entries marked EXISTS were delivered by M1a or M1b; all others are FUTURE. The
Python prototype was removed (ADR 0003). M1a keeps typed IDs in `namespace`;
a separate `domain.rs` is added only when a second module needs shared types.

```text
cloude_pool/
  README.md
  CLAUDE.md
  .claude/rules/
  .claude/skills/pool-change/
  docs/
  Cargo.toml                     # EXISTS: the cloude_pool package (lib + daemon bin) and [workspace] members = ["backend"] (M4-0a)
  backend/                       # EXISTS (M4-0a, ADR 0012): cloude_pool_backend SDK: Backend trait and types, outcome guarantees G1-G6, plugin descriptor/factory, contract suite (feature `contract`)
  Cargo.lock                     # EXISTS: generated and committed
  rust-toolchain.toml            # EXISTS: Rust 1.100.1
  .github/workflows/rust.yml     # EXISTS: fmt/Clippy/locked tests with --workspace, Linux + Windows
  src/
    main.rs                      # EXISTS: only cli::run(PluginSet::builtin()) (M4-0a)
    cli.rs                       # EXISTS (M4-0a): the command line (open/migrate/report, serve, init-keys, restore, init-owner, reset-password, add-local-account, plugins), taking the compiled plugin set
    plugins.rs                   # EXISTS (M4-0a): PluginSet (id grammar, duplicates, enabled subset of a run for `--plugins`)
    lib.rs                       # EXISTS: testable application wiring
    config.rs                    # EXISTS: validated local settings, connection limits
    clock.rs                     # EXISTS (M1b-2): system and fake clocks
    keys.rs                      # EXISTS (M1b-5): key file, recovery key, envelope, keyring
    state.rs                     # EXISTS: exclusive state-directory lock
    domain.rs                    # FUTURE: shared typed IDs/outcomes once needed
    metadata.rs                  # EXISTS: SQLite pools, migrations, snapshots
    namespace/                   # EXISTS: nodes, directories, paths, file versions; locks.rs (M3-2): persistent locks, Actor; policy.rs (M5-1): mirror choices, effective targets, policy generation (ADR 0013)
    backup/                      # EXISTS (M1b-5): settings, checkpoints, retention, restore; runs.rs (M4-4): run record, schedule, daemon handle
    auth/                        # EXISTS (M2-1): owner, sessions, devices, grants/fence
    hosts/                       # EXISTS (M1b-2): registry, localdisk (the built-in plugin since M4-0a), faults; re-exports the SDK contract; providers are external plugins (M8), never modules here
    storage/
      format/                    # EXISTS (M1b-1): frames, AEAD, coding, shard objects
      placement/                 # EXISTS (M1b-3): pure per-host planner, capacity ledger
      pool/                      # EXISTS (M1b-4): write/commit/abandon/recovery; row-granular streaming reads (M3-1); copy (M3-2); mirror.rs (M5-2, M5-3): fills and repairs a host's copy under a job claim; retire.rs, pins.rs (M5-3): gated removal of a copy (ADR 0013 sections 3-4); BackendSet is a shared live registry since M6-2 (ADR 0014 section 3)
    hosts/health.rs              # EXISTS (M6-1): deadlines, backoff, and health of every opened account (ADR 0014)
    secrets.rs                   # EXISTS (M6-3): encrypted provider credentials and their per-account handles (ADR 0014)
    storage/pool/scrub.rs        # EXISTS (M6-4): paced verification of stored shards (ADR 0014)
    mirrors/scrub.rs             # EXISTS (M6-4): repair jobs for damage it found
    storage/pool/relocate.rs     # EXISTS (M6-5): moves shards off draining and lost accounts (ADR 0014)
    mirrors/leaving.rs           # EXISTS (M6-5): drain and declare-lost actions, previews
    storage/pool/reclaim.rs      # EXISTS (M6-6): deletes objects of deleted files, and orphans (ADR 0014)
    mirrors/incidents.rs         # EXISTS (M6-7): one record per outage, whole hosts included; informs only (ADR 0014)
    audit.rs                     # EXISTS (M6-7): the audit log, mostly written by triggers
    http/upkeep.rs               # EXISTS (M6-7): status, audit, settings, drain and loss pages
    mirrors.rs                   # EXISTS (M5-2): mirror jobs, reconciler, bounded worker (ADR 0013); mirrors/actions.rs (M5-3): previewed policy changes, repair; mirrors/status.rs (M5-4): jobs of a file, bounded folder totals
    health/                      # separate account conditions and retry decisions
    http/                        # EXISTS (M2-2, M2-3); mirrors.rs (M5-4): policy, preview, repair, and job pages
      mod.rs                     # EXISTS: default-deny routing, security headers
      guard.rs                   # EXISTS: owner session/CSRF/Origin, device Basic, capability
      limit.rs                   # EXISTS (M2-3): login rate limits per source and global
      linger.rs                  # EXISTS (M3-4): lingering close for refused uploads (ADR 0011 section 4)
      server.rs                  # EXISTS: bounded TLS accept loop, deadlines, drain
      tls.rs                     # EXISTS: owner PEM or generated self-signed certificate
      admin.rs                   # EXISTS: login, device/session page; full UI M4 (admin/)
      html.rs                    # EXISTS: renders askama templates; serves the stylesheet (issue #4)
      files.rs                   # EXISTS (M4-1): file browser over the namespace services /dav uses
      backups.rs                 # EXISTS (M4-4): backup settings, back up now, checkpoints, runs
      accounts.rs                # EXISTS (M4-3): host/account pages from plugin descriptors, check account
      dav/                       # EXISTS (M3-3): own WebDAV handler (ADR 0011 section 3): methods, If header, XML, error map
        failed.rs                # EXISTS (M3-4): failed uploads guard against rclone's cleanup DELETE (ADR 0011 section 4)
    probe/                       # FUTURE M8: owned, bounded runs on backend trait, against any compiled plugin
  templates/                     # EXISTS (issue #4): askama page templates, compiled into the binary
  static/                        # EXISTS (issue #4): admin.css, embedded with include_str!
  migrations/                    # EXISTS: 0001_namespace.sql, 0002_hosts_accounts.sql, 0003_capacity.sql, 0004_content.sql, 0005_keys_backups.sql, 0006_auth.sql, 0007_locks.sql, 0008_plugin_accounts.sql (accounts rebuild + account_storage/account_settings, ADR 0012 section 11), 0009_backup_schedule.sql (schedule column, backup_runs), 0010_mirror_policy.sql (mirror_choices, mirror_settings), 0011_mirror_jobs.sql (mirror_jobs, shard_objects attempts), 0012_mirror_actions.sql (job kinds, shards being retired), 0013 to 0018 (M6, ADR 0014), 0019_mirror_job_lookup.sql (index)
  tests/                         # EXISTS: namespace/version/persistence/format tests
    mount.rs                     # EXISTS (M3-4): real rclone mounts, ignored unless CLOUDE_POOL_RCLONE is set
    mount/windows.rs             # EXISTS (M3-4): rclone.exe with WinFsp from WSL2, ignored unless CLOUDE_POOL_RCLONE_WINDOWS is set
    fixtures/                    # EXISTS: format-v1 shard objects; scenario fixtures FUTURE
  benches/                       # FUTURE: measured workloads, not correctness gates
```

Keep unit tests beside their Rust modules under `#[cfg(test)]`; put externally
observable integration behavior under `tests/`. Begin with one package, not a
workspace for every module. Do not add a catch-all utilities framework or traits
for every struct. Add dependencies only when the slice needs them.

## 3. Dependency boundaries

```text
main -> configuration + HTTP service + tracked background workers
http -> auth + namespace + mirrors + admin/DAV adapters
namespace -> metadata + storage::pool
mirrors -> metadata + storage::placement + durable job intent
jobs -> storage::pool + mirrors + metadata
storage::pool -> format + placement + metadata + hosts trait
health -> hosts trait + metadata
localdisk (built in) -> SDK + its local I/O
probe -> hosts trait                                  # M8 only

# ADR 0012 (SDK and core since M4-0a; no deployment crate or plugin yet):
cloude_pool_backend (SDK) -> tokio io-util, thiserror  # nothing of ours
cloude_pool (core)        -> SDK; re-exports it from hosts
external plugin crate     -> SDK + its own provider client; never core, never other plugins
deployment crate          -> core + selected plugins; registers them in main.rs
```

No provider names, Cargo features per provider, or matches on plugin ids
in the core. The registry stores the plugin id as data.

Admin and DAV must call the same rename, commit, file deletion, and mirror
retirement services. Keep provider names, paths, SQL, and HTTP codes out of the
format layer. Placement takes typed capacities/health/reservations and returns a
plan; it neither contacts providers nor changes an existing stripe profile.

Use distinct HostId, AccountId, FileVersionId, ShardIndex, and PolicyGeneration
types. Separate account authentication, reachability, quota, and lifecycle so
conditions can coexist. Explicit state types aid review but do not replace
transactional validation. Keep crypto and coding separately testable within
`storage::format`; no custom cryptographic algorithms or cross-language codec.

## 4. Account/backend contract

The contract exists (ADR 0005) and since M4-0a is the public plugin
contract in the SDK crate (`backend/src/`, ADR 0012): unchanged data plane,
the outcome guarantees G1-G6 with G3-G5 as per-account capabilities, a
static plugin descriptor, an account factory, and a reusable contract
suite. Define bounded async check/capabilities, quota, put, ranged get, list, and delete
operations. Specify cancellation/deadline behavior and exact resolved Rust APIs
before implementation. Stream or stage data; do not copy the removed Python
prototype's whole-object buffered shape. Support known lengths where a backend requires them.
Record durable upload intent and opaque object identity; unknown upload outcomes
must be reconciled without blind duplicate uploads.

Distinguish unknown, finite, and verified-unlimited limits. Normalize not-found,
expired auth, blocked/manual action, rate limits with retry metadata, temporary
failure, quota/object-slot exhaustion, size limit, integrity failure, and unknown
upload outcome. Backend outcomes are not HTTP status codes. Listings can be
paginated, stale, or incomplete; a partial result is never a full inventory.

Build localdisk and a deterministic faulty wrapper with a fake clock: expired
auth, outages, 429, full quota, corrupt/truncated bytes, missing objects, stale
listing, and upload-success/response-loss. Explicit account/host IDs and data
roots support 5/8/13-account fixtures plus undersized hosts. These use the actual
core services. No live provider SDKs, OAuth, or credentials before M8.

Acceptance requirements carried forward from the removed Python prototype
(its source was absent when removed, so only its documented lessons remain; see
ADR 0003). Each now has a Rust test against localdisk and the fault wrapper
(`tests/backend.rs`, M1b-2; since M4-0a through the SDK's contract suite):

- A ranged get past the end, or a short object, reports a typed range or
  integrity outcome. It never uses a private EOF convention or returns
  zero-filled or truncated bytes as success.
- Put and get stream within a bounded buffer. Nothing requires holding a whole
  object in memory.
- Capability limits distinguish finite, unknown, and verified-unlimited. An
  unknown limit is never treated as unlimited.

## 5. Persistent data responsibilities

Recommended entities, not final SQL DDL:

| Entity | Purpose |
|---|---|
| owner, sessions, device_credentials | Auth principal, revocable sessions and mount credentials |
| hosts, accounts | Backend identities; separate config, auth, reachability, quota, lifecycle |
| inodes | Stable node ID, parent, name, type, timestamps, committed version pointer |
| file_versions | Immutable version identity and staged/uploading/committed/retiring state |
| stripes, shards | Stored k/m, lengths, format/codec identity, integrity metadata |
| mirror_overrides | Node + host + include/exclude; no row means inherit |
| mirror_targets | Desired version/host state and policy generation |
| shard_copies, upload_attempts | Overlapping physical copies and ambiguous outcomes |
| operations, jobs | Preview/confirmation identity, idempotency, leases, retry and progress |
| tombstones | Namespace deletion and retirement intent surviving outages/restarts |
| dav_locks, dav_properties | Durable lock behavior (`dav_locks`, M3-2); dead properties are not stored (M3-3, PROPPATCH refuses) |
| backup_catalog, audit_events | Recovery checkpoints and sanitized admin/security changes |

A single `(shard,host)` row cannot track overlapping source/replacement copies.
A directory has no bulk shard payload: aggregate its files' placements, while
protecting its own existence and policy in namespace snapshots. Backup placement
is explicit, not inferred from directory content coverage.

Prefer SQLx SQLite initially; evaluate a bounded rusqlite worker if needed. Do not
combine both casually. Keep a controlled write path and small read concurrency.
Use a consistent snapshot mechanism; keep live SQLite outside the filesystem that
depends on it. Record the linked SQLite version and synchronization settings.

## 6. Concurrency and resource ownership

Bound transfers globally and per host/account, CPU coding, password verification,
queued bodies, decoder workspace, output buffers, file handles, cache, and staging
space. A per-transfer buffer limit alone is not a process memory budget. Keep
CPU/blocking work off async network workers and bound its admission separately.

Track spawned tasks. Use cooperative cancellation and durable operation state;
dropping a handle, request cancellation, or task abort does not roll back remote
work. Started blocking work needs bounded batches and cooperative stopping.
Provide explicit async finalization/commit; destructors cannot supply the upload
commit contract. Avoid locks held across I/O and blanket Arc<Mutex<_>> designs.

Record durable job intent with namespace/policy transitions, then perform effects
outside short SQL transactions. Reserve capacity and source/retirement leases so
concurrent removals cannot delete one another's assumed survivors. Recheck policy
generation, version, credential revocation, complete mirrors, and job ownership
at the relevant commit/delete boundary. Health is not deletion permission.

Keep application code free of unsafe by default. Dependencies can still use unsafe
or native code and require separate review. Rust does not prove nonce uniqueness,
last-copy safety, idempotency, or durability. Test process interruption, ambiguous
outcomes, and fsync/rename behavior on supported platforms.

## 7. Packaging and verification

At M1a pin a supported toolchain, create the actual Cargo package and lockfile,
and check native requirements/target support. A single executable is a deployment
goal, not a promise of pure-Rust dependencies or universal static linking.

With external plugins:
- The deployment crate, its `Cargo.lock`, and its `deny.toml` are the
  release unit. The build runs on a build machine; the server needs no Rust
  toolchain and never fetches or builds plugins.
- Reproducibility means locked dependency resolution and archived sources,
  not bit-identical binaries.
- See [ADR 0012](decisions/0012-hoster-plugins.md) section 9.

Add formatting, Clippy, locked builds/tests, and Linux/Windows CI with code.
Review advisories/licenses and the actual dependency APIs. Add format/path
property and fuzz tests plus targeted concurrency tests as behavior appears.
See [Rust implementation](rust-implementation.md) for conditional commands and
the DAV acceptance gates. CI runs Rust checks only.

Measure end-to-end release-mode throughput, CPU, peak RSS/staging, range/degraded
latency, cancellation, and shutdown. No speedup is asserted without comparable
workloads and unchanged integrity/durability guarantees.
