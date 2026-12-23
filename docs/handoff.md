# Handoff: state, working agreements, and the next step

Updated 2026-12-23: M5 is merged (PR #31, `ff5d525`; gate #26 accepted by the
owner; CI green on Linux and Windows). All of M6 is implemented on branch
`m6-outages`, pushed, not merged: one commit per issue (#33 to #39), decisions in
issue #32 and ADR 0014. Draft PR #40; the suite also passes on Windows, and so
do the mount tests and audit (`docs/verification.md`). What each slice did and what was not run is in
`docs/verification.md`.
Before that, 2026-12-22: M5-4 (mirror pages, issue #25) is committed on
`m5-mirrors` (`be2a3f2`); M5-3 (owner actions on mirrors, issue #24) is
committed there (`35d7e98`). All M5 slices exist and a pull
request to `main` is open; the suite passes on Linux and natively on
Windows, and so do the 16 Linux and 13 Windows rclone mount cases. The gate
#26 is next.
Before that, 2026-12-21: M4 is complete and merged (PR #20, `cf67234`; gate #9
accepted by the owner). M5 has started on branch `m5-mirrors`, pushed, no
pull request yet (owner's instruction): M5-1 mirror policy (`9f4de91`,
issue #22) and M5-2 mirror jobs (issue #23), with the owner decisions of
#21 in ADR 0013 and an owner-approved amendment of ADR 0007 (committed
mirror copies, migration 0011). CI has not run on that branch yet.
Before that, 2026-12-17: M4-0b-2 (accounts opened one by one with reasons,
issue #2) and M4-0b-3 (`--plugins`, the plugin listing, provider-account
confirmation, issue #3) implemented on Linux, which completes M4-0b. Before that M4-0b-1 (migration 0008, issue
#1; merged in `c6bff2b`, CI green on Linux and Windows). Before that (2026-12-16): planned work and its progress moved to GitHub
(milestone M4, issues #1-#16; section 6). Before that, the M4-0a
follow-up (`397780a`: G1 in localdisk, the G4 suite check, a
late-consistency fixture, a startup binary test; CI green on Linux and
Windows). Before that: M4-0a
(`1619d9f`: backend SDK workspace, plugin set, localdisk as the built-in
plugin, CLI in the library). Before that: M3-5 (atomic DAV preconditions, `/dav` stall
limits; committed in `20c7586` with ADR 0012 revision 2 and owner decisions
D1-D6) and M3-4 (Linux and Windows clients). This is for an agent (Claude Code or a
person) who starts on another machine with only this repository. Read it
after `CLAUDE.md`. Everything here is either recorded elsewhere in the
repository (with a pointer) or was agreed with the owner in conversation and
is written down here for the first time.

## 1. Where the project stands

| Milestone | State | Decisions | Evidence |
|---|---|---|---|
| M0 | Planning delivered | ADR 0001, 0002 | `docs/roadmap.md` |
| M1a namespace foundation | Implemented, Linux only | ADR 0003 | `docs/verification.md` |
| M1b-1 storage format | Implemented | ADR 0004 | same |
| M1b-2 accounts and backends | Implemented | ADR 0005 | same |
| M1b-3 placement and reservations | Implemented | ADR 0006 | same |
| M1b-4 write/read path | Implemented; reads replaced in M3-1 | ADR 0007 | same |
| M1b-5 keys, backups, restore | Implemented | ADR 0008 | same |
| M2-1 auth core | Implemented | ADR 0009 | same |
| M2-2 HTTPS service | Implemented | ADR 0010 | same |
| M2-3 rate limits, log check, M2 gate | Implemented; M2 gate passed on Linux | ADR 0010 sections 8-9 | same |
| M3-1 row-granular streaming reads | Implemented | ADR 0011 section 1 | same |
| M3-2 namespace operations, persistent locks | Implemented | ADR 0011 section 2 | same |
| M3-3 WebDAV handler | Implemented | ADR 0011 section 3 | same |
| M3-4 rclone mounts, M3 gate | Implemented: 15 Linux and 13 Windows client gate tests; server tests pass on Windows; **M3 gate accepted by the owner 2026-12-10** | ADR 0011 section 4 | same |
| M3-5 preconditions and stall limits | Implemented 2026-12-10; server tests pass on Linux and natively on Windows (owner run); 16 Linux and 13 Windows mount client cases pass; committed in `20c7586` | ADR 0011 section 5 | same |
| Hoster plugin architecture | Owner decisions D1-D6 accepted; design in ADR 0012 revision 2 | ADR 0012 | `docs/verification.md` (concept revision) |
| M4-0a SDK and composition | Implemented 2026-12-10 (`1619d9f`), follow-up 2026-12-16 (`397780a`); CI of `397780a` green on Linux and Windows | ADR 0012 section 18 | `docs/verification.md` |
| M4-0b-1 migration 0008 | Implemented 2026-12-17 (`16e9ae9`); CI green on Linux and Windows | ADR 0012 section 11 | `docs/verification.md` |
| M4-0b-2 account opening with reasons | Implemented 2026-12-17, Linux only so far | ADR 0012 section 14 | `docs/verification.md` |
| M4-0b-3 plugin allowlist, listing, provider accounts | Implemented 2026-12-17, Linux only so far | ADR 0012 sections 8, 10 | `docs/verification.md` |
| M4 UI (templates #4, M4-1 to M4-4 #5-#8) | Merged 2026-12-21 (PR #20, `cf67234`); CI green on Linux and Windows; rclone mounts rerun (16 Linux, 13 Windows); **M4 gate #9 accepted by the owner** | ADR 0012 section 15, ADR 0008 section 3a | `docs/verification.md` |
| M6 outages, repair, reclamation | Implemented 2026-12-23 on `m6-outages`, one commit per issue #33-#39; draft PR #40; gate #27 open | ADR 0014 | `docs/verification.md` |
| M5-1 mirror policy model | Committed 2026-12-21 (`9f4de91`) on `m5-mirrors`, Linux only, not merged | ADR 0013 sections 1-2 | `docs/verification.md` |
| M5-2 mirror jobs | Committed 2026-12-21 on `m5-mirrors`, Linux only, not merged | ADR 0013 section 3 (amends ADR 0007) | `docs/verification.md` |
| M5-3 owner actions on mirrors | Committed 2026-12-22 (`35d7e98`) on `m5-mirrors`, Linux only, not merged | ADR 0013 section 4 | `docs/verification.md` |
| M5-4 mirror pages | Committed 2026-12-22 (`be2a3f2`) on `m5-mirrors`; Linux and Windows, not merged | ADR 0013 section 5 | `docs/verification.md` |

This table records finished work. What is planned or in progress (M4
onward) is tracked on GitHub, not here (section 6); scope and gates stay
in `docs/roadmap.md` and the ADRs.

State after M6-7 (2026-12-23, Linux): 547 passed, 0 failed, 33 ignored,
plus the 9 `plugin_startup` cases; fmt, clippy, and deny pass; audit was not
run. Schema version 18.

State after M5-4 (2026-12-22, Linux): 476 passed, 0 failed, 33 ignored,
plus the 9 `plugin_startup` cases; fmt, clippy, and deny pass. Schema
version 12.

State after M5-3 (2026-12-22, Linux): 460 passed, 0 failed, 33 ignored,
plus the 9 `plugin_startup` cases; fmt, clippy (workspace and the SDK
alone), and deny pass; audit was not rerun. Schema version 12.

State after M5-2 (2026-12-21, Linux): `cargo test --locked --workspace
--all-targets` gives 440 passed, 0 failed, 33 ignored, three runs; fmt,
clippy (workspace and the SDK alone), and deny pass; audit was not rerun
(no dependency changed since M4). Schema version 11.

State after M4-0b-3 (2026-12-17, Linux): the same command as below gives
380 passed, 0 failed, 33 ignored, plus the 9 `plugin_startup` cases; fmt,
clippy, deny, and audit pass.

State after the M4-0a follow-up (`397780a`, 2026-12-16):
`cargo test --locked --workspace --all-targets` gives 361 passed, 0
failed, 33 ignored, plus the harness-less `plugin_startup` binary (5
cases); fmt, clippy (workspace and the SDK alone), deny, and audit pass
on Linux. The CI run of `397780a` passed every job on Linux and Windows
(owner report, 2026-12-16). Native Windows outside CI was not run.

State after M3-5: `cargo test --locked --all-targets` gave 338
passed, 0 failed, 33 ignored (29 of them are the rclone mount tests: 16
Linux cases passed with `CLOUDE_POOL_RCLONE`; the 13 Windows cases need
`CLOUDE_POOL_RCLONE_WINDOWS` and passed one at a time); fmt and clippy are
clean; `cargo deny --locked check` passes (audit was not rerun for M3-5;
no dependency changed). After M3-4 it was 325 passed and 32 ignored, with
all 28 mount tests passing. On Windows (owner run, 2026-12-10) the suite
gives 338 passed, 0 failed, 4 ignored; `tests/mount.rs` has no tests when
built for Windows.
The full checks ran on Linux x86_64 (WSL2 through M3-1 and again for
M3-4, Arch Linux for M3-2 and M3-3). The test suite also passed natively
on Windows 11 x86_64 (owner run, 325 passed). Real clients: rclone v1.76.0
on Linux, and on Windows 11 with WinFsp against the server in WSL2. A mount
against a server running on Windows, aarch64, real browsers, other WebDAV
clients, and real providers have never been run; each milestone's "Not run" list in
`docs/verification.md` is authoritative.

What exists for a plugin author (M4-0a): the SDK crate `backend/`
(`cloude_pool_backend`: the `Backend` contract, the plugin descriptor and
factory, and `contract::run` behind the `contract` feature). A deployment
binary is `cloude_pool::cli::run(plugins)` with its plugins added to
`PluginSet::builtin()`. Accounts of other plugins are created through
`Registry::add_plugin_account` (no command or page yet) and opened at the
next start. A plugin that declares `PluginInfo::with_provider_account`
also implements `Backend::provider_account`; its accounts get data once
`Registry::confirm_provider_account` has succeeded.

What exists for a user: the `cloude_pool` binary with `init-owner`,
`reset-password`, `init-keys`, `restore`, and `serve`. The latter serves
HTTPS with login, a device/session page, and WebDAV on `/dav` (501 until
`init-keys` has run). `add-local-account` adds local folders as simulated
accounts (5 per host for files, 3 for small ones). rclone mounts work on
Linux with the documented setup (`docs/access-and-mounting.md` section 6).
Since M4: admin pages for files and versions (placements per host),
hosts and accounts (created from plugin descriptors), and backups
(settings, schedule, run now); scheduled backups run inside `serve`.
Since M5-1/M5-2 (branch `m5-mirrors`): per-host include/exclude choices
on directories and files, writes go to their path's targets, and `serve` runs
the mirror worker, which copies committed versions to targeted hosts
without a complete copy. Since M5-4 the owner changes them on the file
browser's pages, always through a preview; there are a repair and a job
list (`/admin/mirrors`), and a new host is no mirror target until the offer
on its page is confirmed. `CLAUDE.md` lists what must not be reported as working.

## 2. Owner decisions

Recorded in the ADRs (each ADR's status block lists them):
- Rust, one Cargo package (ADR 0002).
- Deleting a directory deletes its subtree; exactly one SQLite writer
  connection, configurable readers (ADR 0003).
- AES-256-GCM; reed-solomon-simd (ADR 0004).
- Licenses: ISC and BSD-3-Clause allowed globally in `deny.toml` (2026-12-08,
  ADR 0010); this replaced the earlier crate-scoped reed-solomon-simd
  exception.
- Data key in a key file in the state directory; metadata backups to none,
  a local directory, chosen accounts, or both (ADR 0008).
- Sessions: 7 days idle, 30 days at most (ADR 0009).
- TLS: the owner's PEM files when given, otherwise a generated self-signed
  certificate (ADR 0010).
- M1a was "verified on Linux only" with Windows deferred; the whole test
  suite has since passed on Windows once (owner run, M3-4).
- WebDAV: an own handler on axum, not dav-server; locks persistent in SQLite
  and shared with browser/admin writes (ADR 0011).
- Overwrite onto directories: a MOVE or COPY with `Overwrite: T` replaces
  any destination kind atomically (ADR 0011, M3-2).
- Locks: bound to the creating device or session; revocation releases them;
  the owner's browser session can break any lock; timeouts at most 1 hour
  (ADR 0011, M3-2).
- WebDAV handler (M3-3): XML with quick-xml; PUT and COPY write to every
  host until mirror policy (M5); a PUT without `Content-Length` or
  `X-Expected-Entity-Length` gets 411; cargo-deny and cargo-audit installed
  (ADR 0011).
- M3-4 (ADR 0011, 2026-12-09):
  - a change (write, delete, move) naming an existing entry in another case
    is refused with 409; reads stay case-insensitive;
  - rclone's cleanup DELETE after a failed upload is refused for 30 s while
    the previous version is current;
  - the documented rclone setup is `full` cache, default write-back,
    `--vfs-case-insensitive`, and `--webdav-encoding`;
  - `add-local-account` now, before the M4 UI;
  - Windows client tests on this machine's Windows host (WinFsp installed
    by the owner, 2026-12-09).
- Hoster plugins (2026-12-09, ADR 0012):
  - build-time plugins, explicitly installed and built;
  - plugins are selected individually, not as repository catalogs, and
    may come from multiple independent sources;
  - all plugins are Rust;
  - real hosters live outside this repository, and a new hoster needs no
    core change;
  - the server never fetches or builds plugins and needs no compiler; at
    runtime it only enables compiled plugins;
  - no dynamic libraries, WebAssembly, IPC, catalogs, or auto-discovery.

  - Decisions D1-D6 (owner, 2026-12-10; ADR 0012 section 20):
    - D1: a dedicated SDK crate; two-package workspace (amends ADR 0002).
    - D2: SDK supplied by git with `[patch.crates-io]` through M7.
      Publication (crates.io or a public repository) and its license are
      still open, to decide before the first third-party plugin.
    - D3: provider secrets encrypted in the metadata database, carried by
      checkpoints; backup-destination credentials come from the operator
      at restore.
    - D4: every compiled plugin enabled by default; `--plugins` restricts.
    - D5: new accounts and settings take effect at restart **only until
      M6**. The M6 shared registry applies them, credential changes, and
      reconnection while running. Changing the compiled plugins (rebuild)
      or `--plugins` (restart) always needs a restart, by design.
    - D6: one pool account per provider account, pool-wide; no placement
      before the provider identity is confirmed.
- Admin UI (issue #4, 2026-12-21): server-rendered with compile-time
  templates (askama, escaping by default) and one embedded stylesheet
  (CSP `style-src 'self'`); no scripts (ADR 0010 section 7).
- rclone for the M3 mount tests may be downloaded from the official release
  (rclone.org or its GitHub releases) into a user-local folder, after
  verifying the published SHA-256, and used only against loopback with local
  test accounts (ADR 0011). This covers rclone for Windows too (owner,
  2026-12-09). It is the only standing download authorization.

Standing constraints from `CLAUDE.md` apply in full: no live secrets, no
provider traffic or real provider code before M8 (and then only in external
plugin repositories), no downloading of external plugin code without
authorization, no third-party skills, no
push, no deletion of remote data, synthetic data and temporary folders only.

## 3. How the owner works with the agent

- The owner gives short instructions: "next step", "M2-2 now", "commit it".
  "Next step" means: take the next slice of the roadmap, plan it briefly,
  implement it with tests, verify it, document it, and report.
- Large milestones are cut into slices (M2-1..M2-3, M3-1..M3-4); each slice
  ends with code, tests, docs, and a verification record.
- Ask only decisions that are genuinely the owner's (security posture,
  scope, licenses, data handling, external downloads). Offer 2-4 options with
  a recommendation and the trade-off. The owner may ask what an option
  means before choosing: explain plainly and honestly, and revise the
  recommendation if the explanation shows it was overstated (this happened
  with lock persistence in M3).
- **Commit only when the owner asks.** Work accumulates uncommitted
  between requests. Push only when the owner asks; `origin` is a private
  GitHub repository, created at the owner's request on 2026-12-08.
- **Work is tracked in GitHub issues** (since 2026-12-16), one issue per
  slice in a milestone per roadmap milestone. Labels: `slice`, `gate`
  (closed only by the owner), `owner-decision`, `known-limit` (accepted,
  not scheduled). Before starting a slice, assign it
  (`gh issue edit <n> --add-assignee @me`) so no second agent starts it;
  M4-0a was built twice in parallel before this rule. **One
  commit per issue, not one PR per issue** (owner, 2026-12-17; the issue
  texts still say one PR): each issue is its own commit, with `Closes #n`
  in its message, and several may share one branch. The full record goes
  in `docs/verification.md`. Pushing the branch and opening a PR follow
  the rule above (when the owner asks); merging stays with the owner. CI
  runs on pull requests and on `main`, not on a pushed branch alone.
- Status lives in the issues, not in these documents: do not add "not
  started" or "next" lists here; close or comment on the issue instead.
- Report at the end of a slice: what now exists, owner decisions applied,
  any correction to something said earlier (say it plainly, as with ring vs
  aws-lc-rs in M2-2), check results with numbers, mutation results, what was
  not tested, and the next step.
- Do not overstate: never call a platform, mount, client, or security
  property tested without running it.

## 4. Verification practice

Every slice runs the full gate from `CLAUDE.md`:

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
cargo deny --locked --workspace check
cargo audit          # check its own exit status, not a pipe's
```

Since M4-0a the repository is a workspace (core plus `backend/`); without
`--workspace` the checks cover only the core package.

**Mutation checks:**
- Each slice also gets a targeted mutation check. No tool is vendored; a
  small throwaway script outside the repository does it.
- For each mutant the script backs up the file, applies an exact string
  replacement (it must match once), runs the focused tests, and restores the
  file.
- It prints a final `SUMMARY` line and verifies the restored files are
  byte-identical.
- Wait on that `SUMMARY` line, never on `pgrep -f` with the script's name:
  that pattern matches the waiting shell itself.
- A surviving mutant gets a new test, or a written reason why it is
  equivalent. Results go into `docs/verification.md`.

**Test conventions:**
- Temporary directories only, and a `FakeClock` for time.
- `tests/common` holds the shared helpers.
- `tests/pool.rs` has the `World` harness: local accounts behind
  `FaultyBackend`. `Faults` can make an account unavailable, corrupt its
  reads, lose put replies, hide objects, and record gets.
- Binary tests run `CARGO_BIN_EXE_cloude_pool`.
- `tests/mount.rs` drives real rclone mounts. Run it with
  `CLOUDE_POOL_RCLONE=<rclone> cargo test --test mount -- --ignored
  --test-threads 2`; add `CLOUDE_POOL_MOUNT_DEBUG=1` to log rclone's
  requests. At `-v`, rclone logs its internal retries only at debug level,
  so assert on server state rather than on log lines. Check `close()`
  errors with `cp`, not `std::fs::write`.
- `tests/common/plugin.rs` holds the test-only plugins with localdisk's
  behavior: `test.folder`, and `test.identified`, which needs a confirmed
  provider account.
- `tests/common/schema.rs` takes a database filled through the library
  back to schema version 7, for upgrade tests. A later migration must be
  undone there too; the helper compares the result with what 0001-0007
  produce and fails otherwise.
- `tests/log_sites.rs` fails when library code gains a print site; review
  the site, then list it. `src/cli.rs` and `src/main.rs` are exempt: their
  output is checked by running the binary.
- `tests/backend.rs` runs the SDK's contract suite (`contract::run`) and
  shows, with deliberately broken backends, that the suite catches each
  violation; a new suite check gets a matching broken backend.
  `contract::settled_put_absence` checks G4 after an armed ambiguous put.
  `tests/common/consistency.rs` withholds G3 and G5 (late first reads,
  stale listings that settle) to exercise the suite's waiting paths.
  `Faults::set_capabilities` makes an account claim less than localdisk
  does; `Faults::report_existing_after_store` stores and then replies
  `AlreadyExists`.

**Records:** each slice adds a section at the top of `docs/verification.md`.
It lists the changes, a check table, new tests, mutation results, and
"Not run". Status lines are kept in sync: `CLAUDE.md`, `README.md`,
`docs/roadmap.md`, `docs/requirements.md`, `docs/architecture.md`, the ADR's
status block, and `docs/rust-implementation.md` for any crate selected.

## 5. Environment

- Toolchain pinned in `rust-toolchain.toml` (rustc 1.100.1). cargo-deny
  0.22.3 and cargo-audit 0.23.0, installed with `cargo install --locked`.
- The first build needs network access for crates and a C compiler, for the
  bundled SQLite and for aws-lc-sys (TLS). CMake is not needed on Linux.
- M3-4 ran on the WSL2 machine (Ubuntu 24.04.5, kernel
  5.15.167.4-microsoft-standard-WSL2, `/dev/fuse` and fusermount3), with
  Windows 11 Pro as its host. rclone v1.76.0 is at
  `~/.local/opt/rclone-v1.76.0/rclone`, and the Windows build at
  `%LOCALAPPDATA%\cloude_pool-test\rclone-v1.76.0\rclone.exe`, both SHA-256
  checked against rclone.org and the GitHub release. WinFsp is installed
  on the Windows host. Windows reaches a server in WSL on `127.0.0.1` (WSL
  NAT localhost forwarding); WSL cannot open a WinFsp mount point, so the
  Windows tests drive files through `powershell.exe`. The test mounts' files
  go to `%LOCALAPPDATA%\cloude_pool-test\mounts`. On this machine `/` is a
  private mount (no propagation).
- M3-2 and M3-3 were built on Arch Linux x86_64 (no rclone there).
- `.github/workflows/rust.yml` targets Linux and Windows on every push. The
  push of `8f6ff9a` failed on Windows at an `unused_mut` in
  `src/http/tls.rs` (the first Windows build ever). The fix and two more
  Windows fixes are in the M3-4 commit (verification, M3-4). With them, the
  owner ran the test suite natively on Windows: 325 passed. The Actions
  run of `e5ce75f` passed every job on Linux and Windows (about 17 min;
  owner report).
- Git: `main` holds everything (`59e19a6` M1a, `e178679` M1b through M3-1,
  `8f6ff9a` M3-2 and M3-3, `e5ce75f` M3-4, `20c7586` M3-5 and ADR 0012
  revision 2). then the M4-0a commit. The remote
  `origin` is a private GitHub repository.
- M4-0a was built on Arch Linux x86_64 (kernel 7.3.7-arch1-1, rustc
  1.100.1); its follow-up on the WSL2 machine (Ubuntu 24.04.5, kernel
  6.18.58.1-microsoft-standard-WSL2).
- GitHub CLI: `gh` 2.107.0 in `~/.local/bin/gh` on the WSL2 machine
  (official release, SHA-256 checked against its checksum file),
  authenticated as the owner's account. It reads issues, PRs, and Actions
  runs, so CI results no longer need an owner report there. Another
  machine needs its own install and `gh auth login`.

### Continuing on another machine

Everything the work needs is in the repository. Nothing machine-local is
required: no secrets, no state directory (tests use temporary folders), no
data. What a new machine needs:

1. **Access to the private repository**, for example
   `git clone https://github.com/xnicknamex/cloude_pool.git` with a GitHub
   login or token that can read it (and push, for commits the owner asks
   for).
2. **Rust 1.100.1** with rustfmt and clippy. With rustup, the pin in
   `rust-toolchain.toml` installs them on the first `cargo` call. A system
   Rust works only if it is exactly 1.100.1.
3. **A C compiler** (gcc or clang) and the usual build tools, for the
   bundled SQLite and aws-lc-sys (TLS); for example `build-essential` on
   Debian/Ubuntu, `base-devel` on Arch. CMake is not needed on Linux.
   Windows: the MSVC build (with aws-lc-sys and SQLite) worked on the
   owner's Windows 11 host, started from the WSL checkout.
4. **Network access** for the first build (crates.io) and for `cargo audit`
   (it fetches the RustSec database).
5. **The audit tools:**
   `cargo install --locked cargo-deny@0.22.3 cargo-audit@0.23.0`.
6. **For M3-4 (rclone mounts):** FUSE (`/dev/fuse` and `fusermount3`, the
   `fuse3` package), and rclone, downloaded only as authorized in section 2
   (official release, SHA-256 checked, user-local folder, loopback only).
   It is on the WSL2 machine only (section 5); set `CLOUDE_POOL_RCLONE` to
   it to run `tests/mount.rs`. The Windows client tests also need WinFsp on
   the Windows host and `CLOUDE_POOL_RCLONE_WINDOWS` naming rclone.exe by
   its WSL path.
7. **Check the machine** with the full gate from section 4. Expected after
   M4-0b-3: fmt and clippy clean, 380 passed, 0 failed, 33
   ignored, and `plugin_startup` prints 9 cases ok;
   deny and audit pass; with rclone, the 29 mount tests pass (16 without
   the Windows ones, which `--skip windows::` leaves out). A different count means something differs; find out what
   before building on it.
8. **Claude Code:** start it in the repository root. `CLAUDE.md`, this
   handoff, `.claude/rules/`, and the `/pool-change` skill are in the
   repository. The agent's memory under `~/.claude` is per machine and is
   not needed: what it held is written here. The mutation scripts were
   throwaway files outside the repository; rebuild them as section 4
   describes.
9. **Record the new machine** (OS, architecture, rustc) in the next
   verification section, as was done when moving from WSL2 to Arch Linux.

## 6. Next step: GitHub milestone M6

Planned work is on GitHub, one milestone per roadmap phase:
[M6 - Outages, repair, and reclamation](https://github.com/xnicknamex/cloude_pool/milestone/3),
then M7-M9. M5 is closed (gate #26 accepted 2026-12-22).
- Work is on branch `m6-outages`, one commit per issue, #33 to #39 in that
  order. The issues close when the branch is merged.
- After the slices: the owner asks for a push and a pull request, CI must be
  green on Linux and Windows, and the owner merges and closes the gate #27.
- #28-#30 are the gates of M7-M9, whose slice issues are written when each
  milestone starts.

Things to know before running `serve` on a pool from before M5:
migrations 0010 and later cannot be undone by an older binary;
every existing host becomes a root target, so the mirror worker starts
copying versions that are not complete on every host at once.

M4-0a is done (ADR 0012 section 18, "M4-0a as implemented"; `1619d9f`
and `397780a`, CI green on Linux and Windows). The M3 gate was accepted
by the owner on 2026-12-10. Not covered there: a mount against a server
running on Windows, other WebDAV clients, aarch64.

The limits accepted with the M3 gate (ADR 0011 sections 3-5) are issues
#10-#16, labeled `known-limit`, with no milestone.
