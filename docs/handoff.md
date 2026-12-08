# Handoff: state, working agreements, and the next step

Updated 2026-12-08, after M3-1. This is for an agent (Claude Code or a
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
| M3-2 to M3-4 | Not started | ADR 0011 | - |
| M4-M8 | Not started | - | `docs/roadmap.md` |

State at this commit: `cargo test --locked --all-targets` gives 252 passed,
0 failed, 4 ignored. fmt, clippy, `cargo deny`, and `cargo audit` are clean.
Everything was verified on Linux x86_64 (WSL2) only. Windows, aarch64, real
browsers, rclone, and real providers have never been run; each milestone's
"Not run" list in `docs/verification.md` is authoritative.

What exists for a user: the `cloude_pool` binary with `init-owner`,
`reset-password`, `init-keys`, `restore`, and `serve`. The latter serves
HTTPS with login, a device/session page, and `/dav`, which authenticates and
then answers 501. There is no WebDAV, no admin directory UI, no mirroring,
and no scheduled backup yet. `CLAUDE.md` lists what must not be reported as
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
- The development machine was Linux x86_64 under WSL2, with `/dev/fuse` and
  fusermount3 present (needed for rclone mounts) and rclone not installed.
- `.github/workflows/rust.yml` targets Linux and Windows and runs on every
  push and pull request. Its first run was triggered by the first push to
  GitHub (2026-12-08); check its result in the repository's Actions tab
  before relying on it. Until a run has passed, Windows remains untested.
- Git: `main` holds everything (`59e19a6` M1a, then M1b through M3-1). The
  remote `origin` is a private GitHub repository; clone it to continue.

## 6. Next step: M3-2

Scope from ADR 0011: the namespace operations WebDAV needs, and persistent
locks. What already exists and what does not:

- **Exists:**
  - `Namespace::move_node` with `MoveMode::ReplaceFile`, an atomic
    overwrite-move of a file (the replaced node is tombstoned and its
    versions kept);
  - `CommitPrecondition::{Any, MustNotExist, CurrentVersion}` on commits;
  - `Pool::commit_fenced`, which re-checks the device or session grant
    inside the commit transaction;
  - recursive delete.
- **Missing, and needing design (owner questions where marked):**
  - **COPY.**
    - Shard headers include the version id, so a copy cannot reuse
      objects under a new version.
    - The options are to share the immutable version between two file
      nodes (reference counting, and retention rules that must then count
      both) or to re-encode through the pool (full transfer, new salt).
    - Likely an owner question, since it trades storage against complexity.
  - **MOVE/COPY onto an existing directory** (WebDAV `Overwrite: T`):
    `move_node` never replaces directories. WebDAV allows deleting the
    destination collection first. Decide whether to support that, and how
    to keep it atomic.
  - **ETags:** derive from the committed version id. Add `If-Match` /
    `If-None-Match` mapping onto `CommitPrecondition`.
  - **Locks:**
    - a migration with a lock table holding the token, root path, depth,
      owner text, timeout, and creator (device or session);
    - lock checks inside the same transactions as namespace and commit
      changes;
    - expiry, and behavior on restart (persistent, per the owner);
    - admin and browser writes must honor them.
  - **Fencing namespace mutations:** mkdir, move, and delete do not yet
    re-check the credential the way commits do (`docs/verification.md`,
    M2-1, "Not run"). Add a fenced variant.
  - **No metadata-only commits for clients:** `Namespace::commit_version`
    can commit versions without content. Only pool writes may be reachable
    from WebDAV (ADR 0007 section 5).

**After M3-2:**
- **M3-3, the WebDAV handler.**
  - It needs an XML crate; quick-xml is the likely choice. That is a new
    dependency: review its license and advisories and record it in
    `docs/rust-implementation.md`.
  - Bound concurrent GETs, so total read memory stays bounded (ADR 0011
    section 1, open points).
  - Stream PUT through `Pool::write` and then `commit_fenced`.
  - Map errors per `docs/access-and-mounting.md` section 5.
  - Pass DAV-1 to DAV-5 as regression tests.
- **M3-4:** download rclone as authorized and run Linux mounts over
  loopback TLS against the M3 gate in `docs/roadmap.md`. Windows waits for
  the owner.
