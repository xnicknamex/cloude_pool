# Handoff: state, working agreements, and the next step

Updated 2026-12-08, after M3-3. This is for an agent (Claude Code or a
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
| M3-3 WebDAV handler | Implemented; no real client run yet | ADR 0011 section 3 | same |
| M3-4 rclone mounts, M3 gate | Not started | ADR 0011 | - |
| M4-M8 | Not started | - | `docs/roadmap.md` |

State after M3-3: `cargo test --locked --all-targets` gives 313 passed,
0 failed, 4 ignored; fmt and clippy are clean; `cargo deny --locked check`
and `cargo audit` pass (installed on the Arch Linux machine for M3-3).
Everything was verified on Linux x86_64 only (WSL2 through M3-1, Arch
Linux for M3-2 and M3-3). Windows, aarch64, real browsers, real WebDAV
clients, rclone, and real providers have never been run; each milestone's
"Not run" list in `docs/verification.md` is authoritative.

What exists for a user: the `cloude_pool` binary with `init-owner`,
`reset-password`, `init-keys`, `restore`, and `serve`. The latter serves
HTTPS with login, a device/session page, and WebDAV on `/dav` (501 until
`init-keys` has run). No command or page adds accounts yet, so a fresh
state directory has no hosts to store content on; tests add local accounts
through the library. There are no mounts tested, no admin directory UI, no
mirroring, and no scheduled backup yet. `CLAUDE.md` lists what must not be reported as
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
- M1a is "verified on Linux only"; Windows testing is deferred
  (`docs/verification.md`, M1a).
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
- rclone for the M3 mount tests may be downloaded from the official release
  (rclone.org or its GitHub releases) into a user-local folder, after
  verifying the published SHA-256, and used only against loopback with local
  test accounts (ADR 0011). This is the only standing download
  authorization.

Standing constraints from `CLAUDE.md` apply in full: no live secrets, no
provider traffic or real provider code before M8, no third-party skills, no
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
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo deny --locked check
cargo audit          # check its own exit status, not a pipe's
```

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
- `tests/log_sites.rs` fails when library code gains a print site; review
  the site, then list it.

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
- M3-2 and M3-3 were built on Arch Linux x86_64 (system rustc 1.100.1,
  matching the pin), with `/dev/fuse` and fusermount3 present. cargo-deny
  and cargo-audit were installed there for M3-3; rclone is not installed.
- The development machine through M3-1 was Linux x86_64 under WSL2, with `/dev/fuse` and
  fusermount3 present (needed for rclone mounts) and rclone not installed.
- `.github/workflows/rust.yml` targets Linux and Windows and runs on every
  push and pull request. Its first run was triggered by the first push to
  GitHub (2026-12-08); check its result in the repository's Actions tab
  before relying on it. Until a run has passed, Windows remains untested.
- Git: `main` holds everything (`59e19a6` M1a, `e178679` M1b through M3-1,
  then one commit for M3-2 and M3-3). The remote `origin` is a private
  GitHub repository; clone it to continue. `gh` is not installed on the
  Arch Linux machine, so CI results of the M3-2/M3-3 push were not checked
  there.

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
   Windows builds have never been run (ADR 0010 notes aws-lc-sys there).
4. **Network access** for the first build (crates.io) and for `cargo audit`
   (it fetches the RustSec database).
5. **The audit tools:**
   `cargo install --locked cargo-deny@0.22.3 cargo-audit@0.23.0`.
6. **For M3-4 (rclone mounts):** FUSE (`/dev/fuse` and `fusermount3`, the
   `fuse3` package), and rclone, downloaded only as authorized in section 2
   (official release, SHA-256 checked, user-local folder, loopback only).
   rclone has not been downloaded on any machine yet.
7. **Check the machine** with the full gate from section 4. Expected at
   M3-3: fmt and clippy clean, 313 passed, 0 failed, 4 ignored; deny and
   audit pass. A different count means something differs; find out what
   before building on it.
8. **Claude Code:** start it in the repository root. `CLAUDE.md`, this
   handoff, `.claude/rules/`, and the `/pool-change` skill are in the
   repository. The agent's memory under `~/.claude` is per machine and is
   not needed: what it held is written here. The mutation scripts were
   throwaway files outside the repository; rebuild them as section 4
   describes.
9. **Record the new machine** (OS, architecture, rustc) in the next
   verification section, as was done when moving from WSL2 to Arch Linux.

## 6. Next step: M3-4, rclone mounts and the M3 gate

M3-3 left the WebDAV handler (ADR 0011 section 3) tested through the router
and over loopback TLS with a hyper client (`tests/dav.rs`). No real WebDAV
client has talked to it. M3-4 is the first one:
- **Get rclone** as authorized (section 2): the official release, SHA-256
  checked, into a user-local folder, used only against loopback with local
  test accounts.
- **Harness.** A test (or script) that sets up local accounts through the
  library (no CLI adds accounts yet), runs `serve` or the router behind
  `http::server::serve` on loopback TLS with the generated certificate, and
  creates a device credential. Then `rclone mount` with `--vfs-cache-mode`
  as chosen, pointing at `https://127.0.0.1:<port>/dav/` and trusting the
  generated certificate (`--ca-cert`).
- **The M3 gate** in `docs/roadmap.md`: nested and empty directories,
  edit/save via temporary file and rename, concurrent clients, Unicode and
  name rules, large files, cancellation and reconnect, credential
  revocation, read-only access; restart lock semantics; the difference
  between rclone's cache acceptance and a server commit.
- **Watch for what clients do that the tests did not:** no `Depth` header
  on PROPFIND (we answer 403), PROPPATCH of file times (we answer 403 per
  property), LOCK before PUT, `Overwrite` defaults, chunked PUTs (411), and
  hrefs with unusual encodings.
- **Decide with the owner:** whether to add an account command before M4
  (setting up accounts by library call is enough for tests), rclone's VFS
  cache mode for the documented setup, and whether Windows mounts stay
  deferred.

Open points from M3-3 that M3-4 may surface (ADR 0011 section 3):
- no body or idle timeout on `/dav`;
- `If-Match` on DELETE/MOVE/COPY is checked just before the operation, not
  inside its transaction;
- staged uploads are reconciled only at the next start when a handler
  future is dropped rather than seeing a body error.
