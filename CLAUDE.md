# cloude_pool: Claude Code

## Actual state and selected language

Rust is the owner-selected production language (ADR 0002). Since M4-0a the
repository is a two-package workspace: the `cloude_pool` package (library
and daemon binary) and the backend SDK `cloude_pool_backend` in `backend/`
(ADR 0012 decision D1); no mixed-language sidecar.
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
section 4). The server's tests pass on Windows (owner run, 2026-12-09); mounts
against a server running on Windows came with M7-6. M3-5 exists (server tests pass on Linux and Windows; the Linux and
Windows mount clients pass):
`If-Match`/`If` ETag conditions pinned into DELETE, MOVE, COPY (`NodePin`),
and limits for stalled bodies, stalled downloads (`src/http/stall.rs`), and
the read-slot wait (ADR 0011 section 5). The M3 gate was accepted by the
owner on 2026-12-10, with the documented limits (ADR 0011 sections 3-5,
`docs/access-and-mounting.md` section 6).
Hoster plugins (ADR 0012; owner decisions 2026-12-09):
- real hosters are build-time Rust plugin crates in external repositories;
- they implement a backend SDK contract and are combined with the core by a
  deployment crate;
- adding a hoster changes no core source; the server never fetches or
  builds plugins;
- M4-0a exists (2026-12-10; follow-up 2026-12-16, CI of `397780a` green
  on Linux and Windows):
  - the SDK `backend/` holds the contract (outcome guarantees G1-G6, with
    G3-G5 as capabilities), the plugin descriptor and factory, and the
    contract suite (feature `contract`);
  - `src/plugins.rs` holds `PluginSet` (id grammar, duplicates);
  - localdisk is the built-in plugin;
  - the CLI is `src/cli.rs` (`cli::run(plugins)`);
  - put reconciliation uses settled absence (G4);
  - localdisk's error after publication is an unknown outcome (F13);
  - localdisk reports NotFound only with its `objects` directory present
    (G1); `contract::settled_put_absence` checks G4;
- M4-0b-1 exists (2026-12-17; issue #1, CI green on both): migration 0008
  (`accounts` rebuilt with a relaxed backend CHECK, `account_storage`,
  `account_settings`), tested on populated version 7 databases
  (`tests/migration_0008.rs`);
- M4-0b-2 exists (2026-12-17, Linux; issue #2):
  - `Registry::add_plugin_account` stores accounts of other plugins;
  - `BackendSet::open` opens accounts one by one and records an
    `AccountUnavailable` reason for each it cannot open; `serve` prints
    them and keeps running (F5);
  - `PluginSet::enable_only` restricts the plugins of a run;
- M4-0b-3 exists (2026-12-17, Linux; issue #3), which completes M4-0b:
  - `serve --plugins <ID,...>` and the `cloude_pool plugins` listing;
  - `Registry::confirm_provider_account` records an account's provider
    account once; until then an account whose plugin needs it gets no data
    (D6). "Check account" on a host's page calls it;
- owner decisions D1-D6 made 2026-12-10:
  - SDK crate and workspace;
  - SDK by git patch through M7, with publication and license still open;
  - secrets encrypted in the metadata database;
  - all compiled plugins enabled by default;
  - restart-based account activation only until M6 (ended by M6-2);
  - one pool account per provider account.

M4 is complete and merged (PR #20, 2026-12-21; gate #9 accepted by the owner;
ADR 0012 section 15, ADR 0008 section 3a): admin pages for files and versions,
hosts and accounts, and backups, with scheduled backups inside `serve`.

M5 is complete and merged (PR #31, 2026-12-22; gate #26 accepted by the owner;
ADR 0013):
- M5-1 (issue #22): mirror policy, an include/exclude choice per host on files
  and directories, inherited otherwise (`src/namespace/policy.rs`, migration
  0010). Writes go to the targets of their path.
- M5-2 (issue #23): durable mirror jobs, the reconciler and the worker inside
  `serve` (`src/mirrors.rs`, `src/storage/pool/mirror.rs`, migration 0011).
- M5-3 (issue #24): previewed start and removal of a host, and repair
  (`src/mirrors/actions.rs`, `src/storage/pool/retire.rs`, migration 0012). A
  removal keeps at least 2 other complete mirrors.
- M5-4 (issue #25): the policy, preview, repair, and job pages
  (`src/http/mirrors.rs`, `src/mirrors/status.rs`). A new host is no mirror
  target, and stores nothing, until the owner confirms the offer on its page.

M6 is complete and merged (PR #40, 2026-12-23; gate #27 accepted by the owner;
ADR 0014; owner decisions in issue #32):
- M6-1 (issue #33): account health with deadlines, backoff, and a whole-host
  breaker around every opened backend (`src/hosts/health.rs`, migration 0013).
- M6-2 (issue #34): `BackendSet` is a shared live registry. New accounts and
  changed settings apply without a restart; running operations keep their
  backend.
- M6-3 (issue #35): provider credentials, encrypted in the metadata database,
  with a per-account handle for plugins and a login page (`src/secrets.rs`,
  migration 0014). Synthetic plugins only.
- M6-4 (issue #36): paced background verification of every shard, and repair
  jobs for the damage it finds (`src/storage/pool/scrub.rs`,
  `src/mirrors/scrub.rs`, migration 0015).
- M6-5 (issue #37): draining an account and declaring one lost, both explicit,
  through `move` jobs (`src/storage/pool/relocate.rs`,
  `src/mirrors/leaving.rs`, migration 0016).
- M6-6 (issue #38): the objects of deleted files are reclaimed after a grace
  period, and orphans of this pool swept; held after a restore until the owner
  allows it (`src/storage/pool/reclaim.rs`, migration 0017).
- M6-7 (issue #39): incidents (one per whole-host outage), alerts after 24
  hours that change nothing, the audit log, and the pages for health, audit,
  settings, draining, and loss (`src/mirrors/incidents.rs`, `src/audit.rs`,
  `src/http/upkeep.rs`, migration 0018).

M7 is in progress on branch `m7-acceptance`, not merged (owner decisions in issue
#41; gate #28 is open, and the owner's to accept):
- M7-1 (issue #42): the scenario matrix names its tests
  (`docs/failure-handling.md` section 7), and a seeded mixed run
  (`tests/soak.rs`).
- M7-2 (issue #43): kills at every provider call of every job
  (`tests/job_crash.rs`).
- M7-3 (issue #44): whole-pool work asks per batch, not per file (migration
  0019); reads replace a late account; the measurements `tests/scale.rs`
  (100,000 files) and `tests/load.rs`, ignored, release builds only.
- M7-4 (issue #45): one log line per event (`src/log.rs`), `/healthz`, the
  owner-only metrics page (`/admin/metrics`), `packaging/` with the systemd unit
  and the archives, and `docs/operating.md`.
- M7-5 (issue #46): `tests/composition.rs` builds a deployment with two plugins
  from outside the workspace (templates in `tests/composition/`); ignored, a
  step of its own in CI.
- M7-6 (issue #47): `tests/mount_upkeep.rs`, outages, a drain, and a loss through
  a mount, with the server on Linux or Windows; every admin page and form in Chrome.
- M7-7 (issue #48): every route with every kind of credential, a search of all
  files for secrets, and in `docs/operating.md` the supported systems and an
  action for each failure.

The Python prototype has been removed. Removing an emptied account from the pool, notifications
outside the server, and real providers (M8) do not exist until listed above. Do not report them as working.

## Checks

Toolchain is pinned in `rust-toolchain.toml`; keep Cargo.lock under version control.

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings  # SDK alone
cargo test --locked --workspace --all-targets
cargo deny --locked --workspace check   # advisories, licenses, sources (deny.toml)
cargo audit                    # optional second RustSec check
```

Tools: cargo-deny 0.22.3 and cargo-audit 0.23.0 (`cargo install --locked`).
The first build needs network access for crates and a C compiler for the
bundled SQLite and aws-lc-sys (TLS). Tests use temporary local folders only. CI
(`.github/workflows/rust.yml`) targets Linux and Windows; it first ran when the
repository was pushed to its private GitHub remote (2026-12-08). Check the
Actions results before relying on them. The run of `e5ce75f` (M3-4) passed on
both: fmt, clippy `-D warnings`, and the tests on `ubuntu-latest` and
`windows-latest`, deny on Linux (owner report, 2026-12-09); so did the run of
`397780a` (M4-0a and its follow-up; owner report, 2026-12-16). The full test suite
also passed natively on the owner's Windows host; audit has only run on Linux.

## Requirements and implementation order

Read `docs/requirements.md` and the relevant part of `docs/roadmap.md`.
M1-M7 use local simulated accounts (localdisk, the fault wrapper, and synthetic
test plugins; no real provider plugin before M8) with the actual namespace/storage, auth,
WebDAV/mounts, admin UI, mirroring, failure, and recovery logic. Do not implement
real provider integrations or run live probes before M8 unless the owner
explicitly changes that roadmap. No live credentials in local tests.

One owner still requires login. Browser sessions and revocable per-device DAV
credentials are distinct; a mount credential never grants management access.
Directories, including empty ones, are real namespace objects. Browser and
mount share services. Mirror membership is inherited per directory/file;
desired membership, physical copies, and job status are separate state.
Hosts may have unequal account counts. Never resize from the smallest host
or co-locate different indexes to conceal insufficient accounts. A plugin
implements backend behavior; it is not a host or an account. Plugin ids are
stable, declared by the plugin, and never derived from repository URLs or
crate names.
- No provider names, provider Cargo features, or provider lists in the
  core.
- A missing or disabled plugin makes accounts unavailable with a reason.
  It is never `NotFound`, never loss, and never deletes or repairs.
- Plugins are trusted code, not a sandbox.

## Start of a session

Read `docs/handoff.md` first: current state, owner decisions, how the owner
works with the agent (commit only when asked, slice reports, decision
questions, GitHub issues per slice), the verification practice, and the
next step (GitHub milestone M6; `gh issue list --milestone "M6 - Outages,
repair, and reclamation"`).

## Read on demand

- `docs/architecture.md`: Cargo/module map and dependency direction.
- `docs/rust-implementation.md`: candidate crates, async ownership, DAV gates, checks.
- `docs/access-and-mounting.md`: auth, mounts, cache/durability boundaries.
- `docs/operating.md`: install, run as a service, watch, update, restore.
- `docs/namespace-and-mirrors.md`: directory/admin behavior and safe retirement.
- `docs/failure-handling.md`: outage states, repair, reconciliation, and tests.
- `docs/decisions/`: accepted language and proposed detailed storage decisions.
- `docs/provider-probe.md`: late-stage, explicitly authorized experiments.
- `docs/decisions/0012-hoster-plugins.md`: plugin SDK, composition, identity,
  availability, trust, and recovery (proposed).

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
download or build external plugin code, commit, push, or delete remote data
without explicit authorization. Instructions
are not an enforced network/security sandbox. For authorized changes, add
behavior/failure tests, run actual focused/full checks, and report untested
platforms. The `/pool-change` skill provides plan, adapter, and review workflows.

## Rust best practices

- Use the installed rust-best-practices skill when writing,
  reviewing, refactoring or debugging Rust code.
- Combine it with the existing pool-change workflow.
- Preserve accepted ADRs and project-specific invariants.
- Report conflicts between generic best practices and
  project requirements before making changes.
- Prefer simple, idiomatic and maintainable solutions.
- Do not refactor unrelated code during feature development.
- Do not introduce abstractions without a concrete benefit.
- Verify changes using the existing project checks.
- Request approval for broad architectural refactoring.
