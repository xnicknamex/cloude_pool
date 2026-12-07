# Verification record

## M1a follow-up - single writer (2026-12-07)

Owner decision: always exactly one writer connection. Removed the writer
setting (`ConnectionLimits` became `ReadConnections`; the
`--write-connections` flag is gone and is now rejected as a usage error). The
daemon reports "connections: N read, 1 write". `BEGIN IMMEDIATE` is kept for
writes.

| Check | Result |
|---|---|
| `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo deny --locked check` | Passed |
| `cargo test --locked --all-targets` | **67 passed, 0 failed**; 2 ignored helper processes. Concurrency tests run with 1 and 4 readers; the mixed test uses 8 readers |

The "multiple writers" results in the next entry describe the removed setting.

## M1a follow-up - state lock and configurable connections (2026-12-07)

Change: `src/state.rs` (exclusive state-directory lock), `ConnectionLimits`
(read and write connection counts, 1-64), daemon flags `--read-connections`
and `--write-connections`, and `BEGIN IMMEDIATE` for every write transaction.
See ADR 0003 section 5.

| Check | Result |
|---|---|
| `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo deny --locked check` | Passed |
| `cargo test --locked --all-targets` | **67 passed, 0 failed** (15 lib unit, 2 binary unit, 2 delete-failure, 28 namespace, 9 persistence, 2 state-lock, 9 versions); 2 ignored helper processes |
| Lock across processes (`tests/state_lock.rs`) | While a child process holds the store, the library gets `AlreadyLocked` and the daemon binary exits 1 with "in use by another cloude_pool process". After the child is killed, the lock is free again and the child's committed write is present |
| Multiple writers | Concurrent same-name creates, cross-moves, and delete-versus-create races pass with 1 and 4 writers. A mixed test with 8 writers and 8 readers leaves no orphans, an ok integrity check, and every live node reachable from the root |
| Mutation: plain `BEGIN` for writes | 4 concurrency tests fail; code restored |
| Mutation: lock never taken | 2 lock tests fail; code restored |
| `cargo run -- --state-dir <tmp> --read-connections 2 --write-connections 2` | Exit 0; reports "connections: 2 read, 2 write" |

Not established: Windows `LockFileEx` behavior (code path compiled only on
Linux here), state directories on network filesystems (advisory locks may not
work there), and write throughput with more than one writer (no gain is
expected; it was not measured).

## M1a follow-up - delete failure tests and timing (2026-12-07)

| Check | Result |
|---|---|
| `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo deny --locked check` | Passed |
| `cargo test --locked --all-targets` | **59 passed, 0 failed** (12 unit, 2 delete-failure, 28 namespace, 8 persistence, 9 versions); 1 ignored helper process |
| Injected failure (`tests/delete_failures.rs`) | A trigger aborts the delete partway, after deeper levels were already tombstoned inside the transaction. Afterwards every node, ID, version pointer, and timestamp is unchanged; no orphans; integrity check ok. Without the fault, the same delete succeeds with complete counts |
| Process kill during delete | A child process deletes a 5.6k-node tree and is killed (`Child::kill`) at 0-150% of the measured delete time. Ran 4 times: kills up to 70-100% of the window left the tree fully intact; later kills left it fully deleted. Never a partial tree or an orphan; `PRAGMA integrity_check` ok; a reported commit was always durable |
| Release timing (temporary test, since removed) | 11k nodes 21 ms; 111k nodes 0.25 s; 1.1M nodes 2.3 s. The next write after each delete took 2-3 ms |

Limits: killing the process is not power loss, because the OS still writes
cached pages to disk. Real power loss or storage failure was not tested. The
kill test was run on Linux only.

## M1a follow-up - recursive delete and dependency audit (2026-12-07)

Change: `Namespace::delete` now deletes a non-empty directory together with
its entire subtree in one transaction, and returns a `DeleteSummary` (see ADR
0003 section 4). `NamespaceError::DirectoryNotEmpty` was removed. Added
`deny.toml` and a CI `dependencies` job.

| Command | Result |
|---|---|
| `cargo fmt --check` | Passed |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed, no warnings |
| `cargo test --locked --all-targets` | **57 passed, 0 failed**: 12 unit, 28 namespace, 9 versions, 8 persistence |
| `cargo deny --locked check` (cargo-deny 0.22.3) | advisories ok, bans ok, licenses ok, sources ok; 2 duplicate-version warnings (`hashbrown`, `syn`, both via sqlx) |
| `cargo audit` (cargo-audit 0.23.0, 1626 RustSec advisories, 156 crates) | No vulnerabilities reported |
| Mutation: tombstone parents first / only the target | Each made 5 tests fail (unit race test, 3 namespace, 1 persistence); code restored |

New delete coverage: a nested subtree with files and empty directories,
summary counts, siblings untouched, retained versions, reuse of names without
resurrecting children, a 64-level chain, a 300-entry directory, descendants
deleted earlier or moved in/out, root and missing paths, persistence across
restart, and creates racing with a delete (raw SQL confirms no live node under
a tombstoned parent). Not established: delete timing on very large trees,
behavior under injected failure partway through a delete (atomicity rests on
the single transaction), Windows, and the CI workflow itself.

## M1a - Rust foundation and persistent namespace (2026-12-07)

Environment: Linux x86_64 (WSL2), rustc/cargo 1.100.1 from `rust-toolchain.toml`.
Dependencies were downloaded from crates.io. Tests use temporary local
directories only: no network access at runtime, no credentials, no providers.

| Command | Result |
|---|---|
| `cargo fmt --check` | Passed (exit 0) |
| `cargo clippy --all-targets -- -D warnings` (also with `--locked`) | Passed, no warnings |
| `cargo test` / `cargo test --locked --all-targets` | **52 passed, 0 failed, 0 ignored**: 11 unit, 25 namespace, 9 versions, 7 persistence |
| `cargo build --locked --release` | Passed |
| `cargo run -- --state-dir <tmp>` | Opened and migrated the database; reported SQLite 3.54.1, schema version 1. Relative or missing directories exit 1; bad arguments exit 2 |
| Mutation check: cycle guard disabled | Two tests failed as expected; guard restored |

Covered: path and name validation, every namespace operation (stat, list with
pagination, create_dir, move/rename, delete, and stage/commit/abandon/inspect
versions), duplicates (including case and NFC variants), invalid paths, empty
and nested-empty directories, moving into self or a descendant, conflicting
destinations, atomic file replacement, preconditions, rollback with no partial
changes, restart persistence, no ID reuse, migrations applied once, snapshot
and restore into a fresh state directory, concurrent same-name creation, and
concurrent cross-moves. SQLite triggers were checked against direct invalid SQL.

**Not run or not established:** Windows build and tests (CI workflow written
but never executed), macOS, GitHub Actions, advisory and license tooling
(at this point; since run, see the follow-up above; licenses inspected through
`cargo metadata`, all permissive), crash or power-loss tests beyond dropping
the store without `close()`, fuzz/property tests, and large-tree performance.
The `cargo test` result does not cover content storage, auth, mounts, or any
other planned feature.

---

# Earlier record - Rust documentation revision

Date: 2026-12-07. Environment: Linux, Python 3.13.5. Inputs were reopened from the
exact supplied v2 ZIP and Rust assessment. This revision changes documentation,
Claude configuration/skill content, and ignore patterns, not production code.
No live account, cloud credentials, or provider traffic was used.

## Checks actually executed

| Check | Result | Scope |
|---|---|---|
| Reference adapter tests | **44 passed in 0.14s**, no skips | Unchanged Python behavior; temporary local data only |
| Reference bytecode compilation | Passed | Source/tests compiled with cache outside the deliverable |
| Byte-for-byte preservation | Passed, 6 code/test/metadata files | Four Python source files, test file, and pyproject.toml versus v2 |
| Reference CI preservation | Passed | Workflow unchanged; no GitHub Actions run claimed |
| Namespace/failure specification preservation | Passed, 2 documents | Existing language-neutral behavior kept byte-for-byte |
| Skill structural validation and packaging | Passed | Complete updated skill, eight files; not behavioral Claude testing |
| Configuration parsing | Passed | TOML, YAML, JSON, rule/skill frontmatter |
| Local Markdown target audit | Passed | Referenced files exist; not remote URLs or full rendering |
| Language/path consistency audit | Passed | No active Go commands, package paths, or production-language instruction |
| Retired instruction-file audit | Passed | No retired root file, imports, or textual references restored |
| Implementation-status audit | Passed | No Cargo package, lockfile, toolchain file, Rust source, or empty production tree |
| Archive integrity and skill identity | Passed | ZIP CRC/path checks; embedded skill matches standalone skill byte-for-byte |

## Commands run

From `prototypes/python-adapter/`, with dependencies already present:

```bash
PYTHONPATH=src PYTHONDONTWRITEBYTECODE=1 python -m pytest -q -p no:cacheprovider
PYTHONPYCACHEPREFIX=/mnt/data/rust_revision/checks/pycache python -m compileall -q src tests
```

The second command's path is the review environment's external cache location,
not a required project path. Source-path testing avoids an unnecessary install
for this unchanged prototype. No new editable installation, wheel build, clean
dependency resolution, or package compatibility result is claimed this time.

The available skill validator and packager were run against the full updated
pool-change directory. A separate static audit parsed configuration, checked
local links, compared preserved files against v2, inspected language/instruction
status, and compared the two archives. Those authoring/validation tools are not
production dependencies. Generated caches and review scripts are not included.

The main archive and separate skill archive contain exactly the same complete
updated skill. Earlier uploaded archives and their standalone skills are unchanged.

## Not executed and not established

No Rust compiler or Cargo executable is available in this environment, and no
Rust application exists in the project. No Rust build, test, resolved dependency
set, advisory/license audit, benchmark, fuzz run, or native-target build was run.
No auth, database namespace, codec, mirror engine, WebDAV, admin UI, provider
probe, or recovery mechanism was implemented. The acceptance tables are plans.

Windows, Linux/Windows mounts, GitHub Actions, Claude Code, the twelve skill
behavioral examples, adversarial security, crash/power-loss tests, and disaster
recovery were not executed. The 44 reference adapter tests prove none of those
future features. Future Cargo commands are clearly conditional on M1a code.

Sources in docs/sources.md retain the supplied assessment's provenance; external
sources were not freshly researched in this editing task. Recheck exact releases,
APIs, advisories, native requirements, and target support during implementation.
Real-provider verification remains deferred until M8 after local acceptance.
