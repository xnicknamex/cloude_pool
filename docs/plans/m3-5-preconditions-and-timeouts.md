# M3-5 plan: atomic DAV preconditions and `/dav` timeouts

Status: **implemented 2026-12-10 on Linux; not committed.** The owner
approved the plan and its defaults. What was built, and where it differs
from this plan, is in ADR 0011 section 5 and `docs/verification.md`. The
differences: PUT also pins `If` ETag conditions; reads are untimed for the
reason found in testing (ADR 0011 section 5); and the copy test replaces
the source on a stalled fake clock, not with a delayed put. A follow-up slice that
closes two open points of ADR 0011 section 3 before the owner decides the
M3 gate. No schema migration, no storage-format change, no new dependency.

## 1. Goal and non-goals

Goal:
- **A. Atomic preconditions.** `If-Match` and the ETag conditions of the
  `If` header on DELETE, MOVE, and COPY are enforced inside the operation's
  transaction, as PUT's already are.
- **B. Bounded stalls on `/dav`.** A client that stops sending a body, or
  stops reading a response, releases its connection, and a GET waiting
  for a read slot does not wait forever.

Non-goals:
- a minimum transfer rate (a client that sends one byte a minute still
  holds a connection; see section 7);
- reconciling staged uploads while the server runs (ADR 0011 open point;
  it stays for M6);
- a single snapshot across PROPFIND pages;
- conditions in tagged `If` lists that name *another* resource (they stay
  checked just before the operation; section 7);
- new command-line flags (the limits are code defaults, adjustable in
  tests).

## 2. Evidence (read in this session)

**Preconditions:**
- `src/http/dav/mod.rs`:
  - `delete`: stats the path, then runs `etag_list_matches`, then
    `ns.delete_as` in a separate transaction.
  - `copy_or_move`: the same pattern on the source, then `move_node_as`
    or `Pool::copy`.
  - `if_header_holds`: evaluates `If` lists against `stat` and
    `locks_covering` outside any transaction.
- `put_precondition` already shows the pattern this slice reuses. It
  evaluates the header against the stat, then pins the observed version
  as `CommitPrecondition::Matches`. The commit checks that pin in its
  transaction (`src/namespace/mod.rs` around line 838).
- `delete_as` and `move_node_as` (`src/namespace/mod.rs`) each run one
  `BEGIN_WRITE` transaction:
  - re-check the fence;
  - `resolve_spelled`;
  - `require_unlocked`;
  - tombstone, or rename.

  Lock tokens are therefore already enforced inside the transaction. Only
  the ETag part is check-then-act.
- `Pool::copy` (`src/storage/pool/copy.rs`):
  - takes a snapshot of the source in a read transaction
    (`copy_snapshot_in`), which fixes the versions it will copy;
  - re-encodes them;
  - publishes in a write transaction.
- `NamespaceError::PreconditionFailed` already maps to 412.
- `etag_list_matches` gives `false` for a node without an ETag
  (directories), so `If-Match` on a directory is always 412 today. This
  slice keeps that.
- 41 call sites use `delete_as`, `move_node_as`, or `copy`, in
  `src/namespace/mod.rs`, `src/http/dav/mod.rs`, `tests/locks.rs`, and
  `tests/pool.rs`.

**Timeouts.** `src/http/server.rs`:
- `max_connections` 256;
- `handshake_timeout` 10 s;
- `header_timeout` 30 s;
- `drain_timeout` 10 s;
- no limit on bodies or on writes;
- browser routes have a 30 s deadline (`BROWSER_DEADLINE`), `/dav` none;
- GET waits for one of 16 read permits (`max_concurrent_reads`) with no
  deadline.

hyper 1.13.1 (`src/proto/h1/conn.rs` in the cargo registry):
- **The header timeout already covers idle keep-alive connections.**
  `poll_read_head` starts `header_read_timeout` when it begins reading a
  request head, including the wait for the next request on a kept-alive
  connection (line 224). An idle connection is closed after 30 s.
- **Reads cannot be timed at the I/O level.** While a handler runs after
  its body has been read, hyper keeps a read pending to detect EOF
  (`poll_read_keep_alive` → `mid_message_detect_eof`). A read-idle timer
  on the TLS stream would therefore cut off a long COPY or a slow commit.
  Body reads are timed in the handler instead. Writes can be timed at
  the I/O level: a write is pending only while the client is not
  reading.

## 3. Design

### A. Pinning the node a condition was evaluated against

- **New type.** In `src/namespace/mod.rs`, add
  `pub struct NodePin { pub node: NodeId, pub version: Option<FileVersionId> }`,
  meaning "the node that a precondition was evaluated against".
- **Check.** Inside the transaction, right after `resolve_spelled`, both
  the node id and the current version must still be equal. Otherwise the
  result is `NamespaceError::PreconditionFailed { path, current }`, with
  nothing changed. The id catches a node replaced at the same path; the
  version catches a new commit.
- **API.** New `delete_checked(path, pin, actor)` and
  `move_node_checked(from, to, mode, pin, actor)`. `delete_as` and
  `move_node_as` delegate with `None`, so the 41 existing call sites stay
  unchanged.
- **COPY.** `Pool::copy` gets `pin: Option<NodePin>` (through a
  `copy_checked` variant), checked in the read transaction of
  `copy_snapshot_in`. That is enough: the snapshot fixes the versions
  copied, so the copy is exactly of the version that matched, even if the
  source changes while it is being re-encoded. The publish transaction
  does not re-check the source; COPY copies what was current when it
  started.
- **Handler.** `delete` and `copy_or_move` evaluate `If-Match` and the
  `If` header as today. If any ETag condition was evaluated against the
  request resource, they pass the pin of the `stat` they used.
  - Unconditional requests pass `None`; their behavior is unchanged.
  - `if_header_holds` reports whether it evaluated an ETag condition
    against the request resource, and the node it saw.
- **Unchanged.** DELETE's failed-upload guard (`FailedUploads`). Its race
  is harmless: the protected version, once replaced, can never become
  current again.

### B. Stall limits

All three limits are fields with defaults in `Limits` (server) and
`DavOptions` (handler). Tests set them to milliseconds.

| Limit | Default | Where | On expiry |
|---|---|---|---|
| `body_idle` | 60 s | `BodyReader` (PUT) and `read_xml_body` (LOCK, PROPFIND, PROPPATCH) | Body read fails with `TimedOut`. `Pool::write` aborts and abandons its staged version (the existing broken-body path). Response 408 with `Connection: close`, no lingering. |
| `write_stall` | 120 s | new `src/http/stall.rs`: `StallGuard<IO>` around the TLS stream in `serve_connection` | A `poll_write` or `poll_flush` pending this long returns `TimedOut`. hyper ends the connection; the download stream is dropped, which cancels its read (`body.rs`) and frees the read permit. |
| `read_permit_wait` | 30 s | GET's `reads.acquire()` | 503 with `Retry-After: 5`. |

- **What counts as idle.** `body_idle` measures only time spent waiting
  for the next frame, from the first `Pending` to the frame. Time in
  which the write path does not poll the body (backpressure from slow
  backend puts) does not count.
- **Choice of defaults:**
  - rclone's own I/O idle timeout (`--timeout`) is 5 min by default, so
    the server gives up first only on a truly stalled client.
  - 60 s covers a mobile uplink pausing.
  - 120 s for writes leaves room for TCP retransmission backoff.

  These are proposals; see section 8.

## 4. Files

- `src/namespace/mod.rs`: `NodePin`, the checked variants, and the pin
  check.
- `src/storage/pool/copy.rs`: the pin in the snapshot transaction.
- `src/http/dav/mod.rs`:
  - pins in `delete` and `copy_or_move`;
  - `if_header_holds` returns what it evaluated;
  - `read_xml_body` gets the idle limit;
  - the read-permit wait;
  - 408 for a timed-out body.
- `src/http/dav/body.rs`: the idle timer in `BodyReader`.
- `src/http/stall.rs` (new) and `src/http/server.rs`: `StallGuard`,
  `Limits` fields.
- Tests: `tests/namespace.rs`, `tests/pool.rs`, `tests/dav.rs`, unit
  tests in `stall.rs` and `body.rs`, and `tests/mount.rs` (one ignored
  rclone case).
- Docs:
  - ADR 0011 section 3 open points;
  - `docs/access-and-mounting.md` (the timeouts clients see);
  - `docs/roadmap.md` (M3-5);
  - `docs/verification.md`;
  - `docs/handoff.md`;
  - `CLAUDE.md`.

## 5. Steps and acceptance checks

Write each test first and watch it fail.

1. **Namespace pins.** In `tests/namespace.rs`, with a deterministic
   interleaving (stat, then another actor commits or replaces, then the
   checked call):
   - a stale version → `PreconditionFailed`, with nothing tombstoned or
     moved and the locks unchanged;
   - a node replaced at the same path (new id) → `PreconditionFailed`;
   - a matching pin → the operation succeeds;
   - `None` behaves exactly like today.
2. **Copy pin.** In `tests/pool.rs`:
   - a stale pin fails before any content transfer: no staged version
     exists and no backend object is written (localdisk object count);
   - a matching pin copies the pinned version even if the source is
     replaced during the copy (fault-wrapper delay on puts).
3. **Handler.** In `tests/dav.rs`, the header semantics must be
   unchanged:
   - a matching `If-Match` → 204/201, a non-matching one → 412;
   - `If` with an ETag → as today;
   - unconditional → as today.

   Every existing DAV test must still pass.
4. **Body idle.**
   - Unit test with paused time: a body that sends one frame and then
     waits forever fails with `TimedOut` after `body_idle`.
   - Unit test: a reader that is not polled is never timed out.
   - Loopback TLS: a PUT that sends half its body and stalls → 408 or a
     closed connection, the old version intact, no staged version left
     (pool state), and a new connection works.
5. **Write stall.**
   - Unit test with `tokio::io::duplex` and a small buffer: a write
     pending longer than `write_stall` → `TimedOut`, and progress resets
     the timer.
   - Loopback TLS: a GET of a multi-megabyte file whose client reads
     nothing → the connection is closed. Then 16 parallel GETs succeed,
     showing the permit was released.
6. **The negative case.** A COPY whose re-encoding takes longer than
   `body_idle` and `write_stall` (fault-wrapper put delay) completes with
   201. The connection is not cut off while the handler works.
7. **Keep-alive.** A loopback test that an idle kept-alive connection is
   closed after `header_timeout`, as regression evidence for the hyper
   finding.
8. **Read permit.** With 16 GETs holding permits (stalled readers,
   `write_stall` long), the 17th → 503 with `Retry-After` after
   `read_permit_wait`.
9. **Mount (Linux, ignored unless `CLOUDE_POOL_RCLONE`).** A mount left
   idle longer than `header_timeout`, then a write and a read, both
   succeed (rclone reconnects). Windows: the same case in
   `tests/mount/windows.rs`, when the owner runs it.
10. **Checks.** `cargo fmt --all -- --check`,
    `cargo clippy --locked --all-targets -- -D warnings`,
    `cargo test --locked --all-targets`, `cargo deny --locked check`.
    Record the results in `docs/verification.md`.

## 6. Invariants kept, and rollback

- No partial upload is ever published.
- A timed-out PUT leaves the previous version current and abandons its
  staged version in the same request, through the existing path.
- A timeout never runs a commit or rollback by Drop: dropped handlers
  stay what they are today. A staged upload left by a dropped handler is
  abandoned at the next `Pool::open` (the open point that remains).
- The fence and lock checks stay in the same transaction; the pin is one
  more check there.
- Rollback: revert the commit. No migration, format change, or persisted
  state.

## 7. Remaining risks after the slice

- **Slow drip.** A client sending a little data within every `body_idle`
  still holds a connection. That needs a valid device credential; a rate
  floor is left for later.
- **Tagged `If` conditions** on resources other than the request URI
  (for example, the MOVE destination) stay check-then-act. No tested
  client sends them.
- **Long DELETE, MOVE, and PROPFIND handlers** have no total deadline.
  Their work is bounded by the node limits.
- **Windows.** Behavior on Windows is unknown until the owner runs the
  mount case there.

## 8. Owner decisions

1. **The defaults:** 60 s body idle, 120 s write stall, 30 s read-permit
   wait. Recommended as written.
2. **Timing.** Run this slice as M3-5 before the gate decision
   (recommended), or accept the gate now and do it alongside M4-0a.
3. **Tagged `If` conditions** on other resources stay check-then-act.
   Recommended.
