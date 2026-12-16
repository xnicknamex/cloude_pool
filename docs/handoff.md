# Handoff: state, working agreements, and the next step

Updated 2026-12-10, after M4-0a (backend SDK workspace, plugin set,
localdisk as the built-in plugin, CLI in the library; Linux only;
committed and pushed, CI result not yet checked). Before that: M3-5 (atomic DAV preconditions, `/dav` stall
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
| M4-0a SDK and composition | Implemented 2026-12-10 on Linux (Arch); committed and pushed; check the CI run (Linux and Windows) | ADR 0012 section 18 | `docs/verification.md` |
| M4-0b generic registry and availability | Not started | ADR 0012 sections 11-14, 18 | `docs/verification.md` (migration 0008 experiment) |
| M4-M8 | Not started | - | `docs/roadmap.md` |

State after the M4-0a follow-up (2026-12-16, not committed):
`cargo test --locked --workspace --all-targets` gives 361 passed, 0
failed, 33 ignored, plus the harness-less `plugin_startup` binary (5
cases); fmt, clippy (workspace and the SDK alone), deny, and audit pass
on Linux. Windows and CI have not run M4-0a or the follow-up.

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
`PluginSet::builtin()`. Accounts of a plugin other than localdisk cannot
be stored yet (M4-0b).

What exists for a user: the `cloude_pool` binary with `init-owner`,
`reset-password`, `init-keys`, `restore`, and `serve`. The latter serves
HTTPS with login, a device/session page, and WebDAV on `/dav` (501 until
`init-keys` has run). `add-local-account` adds local folders as simulated
accounts (5 per host for files, 3 for small ones). rclone mounts work on
Linux with the documented setup (`docs/access-and-mounting.md` section 6).
There is no admin directory UI, no mirroring, and no scheduled backup yet. `CLAUDE.md` lists what must not be reported as
working.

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
  1.100.1).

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
   the M4-0a follow-up: fmt and clippy clean, 361 passed, 0 failed, 33
   ignored, and `plugin_startup` prints 5 cases ok;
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

## 6. Next step: M4-0b, then M4

M4-0a is implemented (ADR 0012 section 18, "M4-0a as implemented"):
- the SDK workspace;
- the outcome guarantees split out of `consistent_listing`;
- `PluginSet`, localdisk as the built-in plugin, the CLI in the library;
- the reusable contract suite;
- the F13 fix.

Its gate passed on Linux. Before relying on it elsewhere:
- **CI:** M4-0a is pushed. Have the owner check the Actions run: the
  workflow now runs the checks with `--workspace` and checks the SDK alone
  (`gh` is not installed here). Record the result in `docs/verification.md`.
- **Windows:** M4-0a's tests have not run on Windows. The CI run covers
  that.

Then **M4-0b** (ADR 0012 sections 11-14 and 18):
- migration 0008, the tested no-transaction rebuild with the
  `account_storage` and `account_settings` tables;
- per-account availability with reasons, and one failed account no longer
  aborting startup (F5);
- `--plugins` and `cloude_pool plugins`;
- restart-based activation (D5) and provider-account uniqueness (D6);
- a test-only second plugin in `tests/common`.

Then M4 (admin UI, including plugin-aware host and account pages), per
`docs/roadmap.md`. The M3 gate was accepted by the owner on 2026-12-10.
Not covered there: a mount against a server running on Windows, other
WebDAV clients, aarch64.

Open points (ADR 0011 sections 3-5):
- a client that sends a little within every idle limit holds a
  connection (it needs a device credential);
- tagged `If` conditions on a resource other than the request URI are
  checked just before the operation;
- staged uploads of dropped handlers are reconciled only at the next start;
- pending uploads that the server refuses (reserved names, read-only or
  revoked devices) stay pending in rclone forever, visible only in its log;
- Windows applications are not told about refused commits (without a cache)
  or refused deletes;
- the cleanup guard is built on rclone's behavior; other clients unknown;
- a rare rclone hang after an unmount on Linux (two of fifteen parallel
  full runs), possibly a copy of the mount in another mount namespace.
