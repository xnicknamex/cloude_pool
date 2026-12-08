# ADR 0006 - Per-host placement and capacity reservations

Status: **implemented as M1b-3 (2026-12-08).** These are implementation
decisions within ADR 0001, architecture section 3, and the storage rules.
The write/read path that uses them is M1b-4.

## 1. Planner (`src/storage/placement/mod.rs`, pure)

- **Per host, independently.** `plan_host` sees only one host's accounts.
  Every stripe gets k+m *distinct* accounts of that host. The profile comes
  from the version identity and is never narrowed. Another host's account
  count never changes a plan. A host that cannot comply returns
  `Blocked::TooFewEligibleAccounts` or `Blocked::InsufficientCapacity
  { stripe, needed, fitting }`. It never co-locates indexes or shrinks.
- **Eligibility per account** is reported, not worked around:
  - Lifecycle: only `active` takes new shards.
  - Availability: the caller passes the set of accounts it currently
    considers unavailable. Health state is M6.
  - A capacity observation must exist.
  - Byte quota, object slots, and maximum object size must all be known.
    `Unknown` excludes the account and is never read as unlimited.
  - The largest object of the version must fit the account's size limit.
- **Room** = byte limit - repair headroom - observed usage - outstanding
  reservations. Object slots are computed the same way, without headroom.
- **Repair headroom** is a percentage of each finite byte limit, 10% by
  default and at most 50%. `Purpose::Write` must leave it free;
  `Purpose::Repair` may use it, so protection can be restored on nearly full
  accounts.
- **Selection** is greedy and deterministic. Each stripe takes, in order:
  - the k+m accounts that can still take the most objects, meaning the
    tighter of byte room ÷ object size and remaining slots;
  - then those with the most bytes;
  - then the lowest account id.

  A bytes-only order was rejected: a random search found a slot-limited case
  where it places 3 stripes while 4 fit. That case is now the
  `slot_limited_accounts_are_not_stranded` unit test. The objects-first order
  matched the exact optimum (`max s : Σ min(units_i, s) ≥ (k+m)·s`) in
  200,000 random cases. This is evidence, not a proof. The last stripe may be
  smaller and is sized exactly.
- **Size of a plan:** `stripes × (k+m)` account ids. The caller bounds it
  through the version size and frames per stripe. For example, 1 TiB at the
  default 3+2 geometry is about 11,000 stripes.

## 2. Capacity ledger (`src/storage/placement/ledger.rs`, migration 0003)

- **`account_capacity`:** one latest observation per account (bytes used and
  limit, objects used and limit, max object size, observed time). Each limit
  is stored as a kind (`unknown`/`finite`/`unlimited`) plus a value. CHECKs
  tie the value to the kind. `record` takes the backend's `Quota` and
  `Capabilities` and replaces the previous row.
- **`capacity_reservations`:** one row per (version, account), holding the
  bytes and object count planned there. Rows are aggregated per account, not
  per shard; shard rows arrive with M1b-4.
- **`reserve`** does all of the following in one `BEGIN IMMEDIATE`
  transaction:
  1. Checks that the version exists, is `staged`, matches the identity's
     plaintext length, and holds no reservation yet.
  2. Checks that the host list has no duplicates and every host exists.
  3. Plans every host from observations minus outstanding reservations.
  4. Inserts rows for placed hosts only.

  Any error rolls the whole request back, including rows already inserted for
  earlier hosts. Because the write transaction serializes reservations,
  concurrent requests cannot overcommit an account (tested with 12 racing
  requests).
- **`release(version)`** drops a version's reservations.
- **`settle(version, account)`** moves one reservation into observed usage,
  so the space stays counted until the next quota observation replaces the
  row.
- **Backstops:**
  - A trigger refuses reservations for any version that is not `staged`.
  - Foreign keys require a real version and account.
  - CHECKs forbid negative amounts and inconsistent limit kinds.
  - Versions and accounts are never hard-deleted.
- **`reserve_in`** is the crate-internal form that runs inside a caller's
  transaction. M1b-4 must use it to persist the planned stripe→account
  assignment (shard rows) atomically with the reservations.

## 3. Consequences and open points

- Errors are conservative in one direction only. An observation taken after
  an upload but before its `settle` counts those bytes twice until the next
  observation. Nothing makes the ledger count less than is reserved or
  stored.
- Today, a reservation outlives an abandoned or committed version unless
  `release` or `settle` is called. M1b-4 orchestration must release or settle
  on every outcome, and reconciliation after a crash must find versions that
  still hold reservations but are no longer staged. This leaks space (safe);
  it does not lose data.
- The current plan is returned but not persisted. Until M1b-4 persists shard
  rows, a crash between `reserve` and uploading keeps reservations without a
  plan. That is acceptable only because nothing uploads yet.
- Moving shards between accounts for rebalancing, draining, or repair is
  M5/M6. `Purpose::Repair` exists so those jobs can share the planner.
- Mirrors (desired host sets per directory/file) are M5. Here, the caller
  names the hosts.
- **Platforms:** verified on Linux x86_64 only. Windows remains deferred.
