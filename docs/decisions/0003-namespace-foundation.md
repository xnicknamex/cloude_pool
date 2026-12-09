# ADR 0003 - M1a namespace foundation decisions

Status: **implemented in M1a (2026-12-07); owner review requested** for the
naming profile (section 3), which docs/access-and-mounting.md left open for M1/M3.
Changing any of these later needs a migration and updated tests, not a silent edit.

## 1. Prototype removal

The owner asked on 2026-12-07 to remove the Python adapter prototype and its
Python-only tooling. When inspected, `prototypes/` was already an empty
directory: the source and the "44 test cases" described in earlier documents
were not in the working tree, and no copy was found. The empty directory, the
Python CI workflow, and the Python ignore patterns were removed. ADR 0002's
"retain the Python adapter as reference" clause is superseded by this request.

Because the code was absent, edge cases could not be extracted from it. What
the documents record about it is carried into the Rust requirements
(architecture section 4): proper range semantics instead of the prototype's
private EOF convention, no whole-object buffered interface, and explicit
finite/unknown/unlimited limits.

## 2. Toolchain and dependencies

| Item | Selection | Reason |
|---|---|---|
| Toolchain | Rust 1.100.1 (stable, 2026-11-25), edition 2024 | Current stable per `rustup check`; sqlx 0.9.1 needs >= 1.94 |
| SQLite access | sqlx 0.9.1: `runtime-tokio`, `sqlite-bundled`, `migrate`, `macros`; no default features | Preferred by architecture section 5; no rusqlite mixed in |
| Linked SQLite | 3.54.1 via libsqlite3-sys 0.40.0 (bundled, built with a C compiler) | At least 3.51.3 (WAL-reset fix); asserted by a unit test |
| Runtime | tokio 1.54.1 (`rt-multi-thread`, `macros`) | Required by sqlx; the planned HTTP stack uses it |
| Errors | thiserror 2.0.21 | Typed error enums without hand-written boilerplate |
| Name keys | unicode-normalization 0.1.26 | NFC for the comparison key |
| Tests | tempfile 3.27.0 (dev only) | Isolated temporary state directories |

Native requirement: a C compiler for the bundled SQLite (gcc/clang on Linux,
MSVC on Windows). Only Linux x86_64 was built and tested locally.

## 3. Naming profile

Names are stored exactly as supplied. Uniqueness and lookup use a key computed
as NFC, then lowercase, then NFC: case-preserving, case-insensitive, and
normalization-insensitive. This matches what Windows clients can show and
stops two visually identical names from coexisting. A case-only rename is
allowed.

Amended 2026-12-09 (owner decision, ADR 0011 section 4): a change (write,
create, delete, move) must name existing entries with their stored spelling,
equal up to Unicode normalization but not up to case, or it is refused.
Reads still find entries case-insensitively. A case-sensitive client
(a Linux mount) otherwise replaced or deleted another file than the one it
named.

Rejected names: empty, `.`, `..`, over 255 UTF-8 bytes, control characters,
`/ \ < > : " | ? *`, a trailing space or `.`, and Windows device names
(`CON PRN AUX NUL COM1-9 LPT1-9`, including superscript-digit variants and
names with an extension). Input paths are absolute, at most 4096 bytes, with
repeated and trailing `/` collapsed. `.` and `..` components are rejected, not
resolved. Names are never silently rewritten.

The rules are deliberately strict: relaxing them later stays compatible with
stored names, tightening them would not. Known limitations:

- Keys depend on the Unicode tables in the toolchain and in unicode-normalization.
  A table change could need a key-recomputation migration.
- Moves can produce a total path longer than 4096 bytes. Only input paths are
  limited.

## 4. Metadata model

- `nodes`: stable `AUTOINCREMENT` IDs, never reused. Parent, name, key, kind,
  current version, and timestamps. One root (ID 1). Live sibling keys are unique
  through a partial unique index.
- Deletion writes a tombstone (`deleted_at_ms`). Rows are never hard-deleted in
  M1a, so IDs stay unique and replaced or deleted versions stay attributable.
  The name becomes reusable.
- Deleting a directory also deletes everything below it (owner decision,
  2026-12-07). The whole subtree is tombstoned in one write transaction: all or
  nothing. The live subtree is collected into a SQLite temp table, not Rust
  memory, and tombstoned deepest level first, so the "no live children" trigger
  still checks each tombstone. The call returns a `DeleteSummary` of
  directories and files removed. The single writer is held for the whole
  delete, so other writes queue behind it; reads continue from the last
  committed snapshot. Measured (release, WSL2): 11k nodes 21 ms, 111k nodes
  0.25 s, 1.1M nodes 2.3 s, linear at about 2 us/node. If multi-second pauses
  matter later, tombstone the subtree root at once and reap descendants in
  background batches. Deleted files' versions
  are retained. Freeing their stored content (M1b onward) must happen in later
  jobs outside this transaction, which recheck the tombstone.
- The old "delete only if empty" behavior is gone. If M3 needs POSIX `rmdir`
  semantics, it should add an explicit empty-only mode, not a list-then-delete
  check that can race.
- `file_versions`: `staged`, then `committed` or `abandoned`, with logical size.
  A staged version is invisible. `commit_version` publishes it in one
  transaction, creating the file or switching its current version, guarded by
  `Any`, `MustNotExist`, or `CurrentVersion(id)`. Older committed versions are
  retained; there is no GC yet.
- `move_node` keeps the node ID. Cycles are rejected inside the write
  transaction. `MoveMode::ReplaceFile` atomically tombstones an existing
  destination file (file onto file only). M3-2 added `MoveMode::Replace`,
  which replaces any destination kind atomically (ADR 0011 section 2).
- SQLite triggers back up the service invariants: parent is a live directory,
  root is immutable, no hard deletes, no tombstoning a directory that has
  children, kind is immutable, the current version is committed for its node,
  and version state moves forward only. Cycle prevention is service-only
  (SQLite triggers cannot use recursive CTEs).

## 5. Process ownership, connections, and transactions

**One process per state directory.** `StateLock` takes an exclusive OS lock
(`flock` on Unix, `LockFileEx` on Windows) on `<state_dir>/cloude_pool.lock`
before anything else. `MetadataStore::open` consumes the lock, so the store
cannot be opened without it. The lock is released when the store is closed,
after all connections are closed, or when the process dies. A killed daemon
therefore leaves no stale lock. A second daemon, or a second store opened in
the same process, fails with "in use by another cloude_pool process". Test
helpers that open a raw SQLite connection for fault injection deliberately
bypass the lock.

**Connections: exactly one writer, configurable readers** (owner decision,
2026-12-07). All writes go through one writer connection, with no setting to
change that. SQLite runs one write transaction at a time anyway; a short
trial with several writer connections added contention and no throughput, and
was removed. Readers are configurable through `ReadConnections` (1-64, default
4; daemon flag `--read-connections`). They run in parallel on committed WAL
snapshots, and the writer never blocks them.

- Write transactions still start with `BEGIN IMMEDIATE`, so they hold the
  write lock from their first statement. With one writer this costs nothing.
  It keeps check-then-write operations (duplicate names, cycle checks,
  recursive delete) correct even if something outside the daemon, such as
  the `sqlite3` tool, writes to the file.
- Waiting for the writer connection and waiting on SQLite's write lock share
  one 30 s limit (`LOCK_WAIT`).

Other settings: `synchronous=FULL`, foreign keys on. Each operation resolves
paths and writes inside a single transaction and finalizes explicitly: commit
on success, an awaited rollback on error. Neither depends on Drop. Snapshots
use `VACUUM INTO` to a path that must not already exist.

## 6. Future compatibility

Stable node IDs let later per-node mirror overrides, jobs, and tombstone checks
attach to nodes that survive renames. The namespace API takes no principal:
authentication (M2) and DAV (M3) sit in front of the same service. Nothing here
depends on host or account counts.
