# ADR 0005 - Host/account registry and backend contract

Status: **implemented as M1b-2 (2026-12-08).** These are implementation
decisions within architecture section 4 and docs/failure-handling.md. Real
provider adapters remain M8.

**Superseded in part by [ADR 0012](0012-hoster-plugins.md) (2026-12-09).**
What is still valid:
- The contract in section 2.
- Localdisk (section 3) and the fault wrapper (section 4).
- The registry rules in section 1: no hard deletes, immutable identity, a
  lifecycle kept separate from observations, and unknown limits never
  treated as unlimited. These stay valid and implemented.

What changes (proposed, not implemented):
- Real provider adapters will be external plugin crates, not modules of
  `src/hosts/`.
- The contract types move into a backend SDK crate and are re-exported
  here.
- `ListCursor` and the range/list helpers become constructible outside
  the crate.
- The closed `AccountBackend::LocalDisk` enum and the
  `backend IN ('localdisk')` constraint become a generic plugin id,
  location, layout, and settings (planned migration 0008). The stored value
  `localdisk` stays the built-in plugin's id.
- `tests/backend.rs`'s contract becomes a reusable, capability-aware suite;
  its exact-quota checks stay localdisk-only.
- Revision 2 of ADR 0012 (2026-12-10) found two things here:
  - `consistent_listing` (section 2) is also used by the pool as proof
    that an ambiguous put published nothing. That is a different
    guarantee, and it becomes its own capability.
  - Localdisk returns `Io` if the directory fsync fails after the object
    is already linked; that is fixed in M4-0a.

  The publication order in section 3 itself is unchanged.

## 1. Registry (`src/hosts/registry.rs`, migration 0002)

- **Hosts:** a label (unique, case-insensitive) and a failure-domain label.
  Accounts belong to exactly one host. Account counts per host are
  independent; nothing derives a width from the smallest host.
- **Rows** are never hard-deleted. An account's host, backend, and root are
  immutable, and `removed` is final. Database triggers enforce all of this.
- **Lifecycle** (`active`, `disabled`, `draining`, `declared_lost`,
  `removed`) is stored apart from authentication, reachability, and capacity,
  which are M6 observations, so the conditions can coexist. The service only
  toggles `active`/`disabled`; draining, loss, and removal wait for their
  safety checks (M5/M6).
- **Localdisk roots** must be existing absolute directories and are stored
  canonicalized. No root may equal, contain, or lie inside another account's
  root, so distinct accounts are physically distinct. No root may overlap the
  state directory that holds the metadata database.
- **Limits:** byte quota, object slots, and maximum object size are
  simulation settings. NULL means unknown, which is never treated as
  unlimited.

## 2. Backend contract (`src/hosts/backend.rs`)

- **Shape:** a dyn-compatible `Backend` trait with boxed futures, so one
  registry can hold differing backends later. Operations: capabilities,
  check, quota, put, ranged get, head, paged list, and delete.
- **Bodies** are `AsyncRead`/`AsyncWrite` trait objects streamed through
  fixed 64 KiB buffers (tested: no request or write exceeds it).
- **Immutable objects:** put creates or fails with `AlreadyExists`.
- **Exact lengths:** a short or long body publishes nothing. A ranged get
  returns exactly the range or fails: `RangeNotSatisfiable { object_len }`
  past the end, `Integrity` on a short read. Zero-filled or truncated
  success does not exist.
- **Normalized outcomes:** not found, already exists, auth expired, blocked,
  rate limited (with retry-after), unavailable, quota or object-slot
  exhaustion, object too large, integrity, unknown outcome, body length, and
  I/O. Only unavailable, rate limited, and I/O count as retryable.
- **Cancellation and deadlines:** callers apply deadlines by dropping the
  future, for example with a Tokio timeout. A dropped or timed-out put, like
  `UnknownOutcome`, must be reconciled with `head` before any retry; it is
  never assumed to have failed. Dropping never publishes a partial object.
- **Listings** are paged with opaque cursors and are evidence, not
  inventory. Absence from a listing never proves deletion.
- **Missing infrastructure:** a missing account directory is an account I/O
  failure, never "object not found".

## 3. Localdisk (`src/hosts/localdisk.rs`)

- **Publication:** a put writes and fsyncs `staging/<unique>.tmp`, then
  hard-links it into `objects/`. The link fails if the name exists, so
  nothing is overwritten. The objects directory is fsynced on Unix; on
  Windows that step is skipped (NTFS journals the link; not tested).
- **Interrupted puts:** staging leftovers are deleted when the account is
  opened.
- **Usage counters** are an in-memory admission estimate, rebuilt from disk
  at open and reserved atomically before a put. A put cancelled just after
  publication can leave the estimate low until the next open. Durable
  capacity reservations belong to placement (M1b-3).
- **Listing** reads the whole directory per page. That is acceptable for
  local simulation only.

## 4. Fault wrapper and clock (`src/hosts/faulty.rs`, `src/clock.rs`)

`FaultyBackend<B>` wraps any backend and is driven by a `Clock`;
`FakeClock` time moves only when a test advances it.

- **Conditions:** unavailable, auth expired, blocked, rate limited, and quota
  full can be set with optional end times.
- **Coexistence:** conditions coexist. An operation reports the most severe:
  blocked, auth expired, unavailable, then rate limited. A full quota fails
  only puts.
- **Other faults:** latency, corrupt reads (first byte inverted), puts that
  store but lose their reply, puts that fail before storing, hidden
  (positively missing) objects, and stale listings.
- **Shared state:** the settings sit behind a small mutex that is never held
  across an await.
