# ADR 0007 - Content write/read path

Status: **implemented as M1b-4 (2026-12-08); reads replaced in M3-1 (ADR
0011 section 1).** These are implementation
decisions within ADR 0001 (commit and acknowledgement), ADR 0004 (format),
ADR 0005 (backends), and ADR 0006 (placement). Key storage and recovery,
plus backup/restore, are M1b-5.

## 1. Records (migration 0004)

- **`pool_identity`:** one random 16-byte pool id, created by the migration
  using SQLite's OS-seeded randomness. It is immutable and is part of every
  object name and shard header.
- **`version_content`:** the format parameters of a non-empty version: key
  id, 32-byte salt, profile, frames per stripe, and stripe count. It is
  inserted only for a staged, non-empty version and is never changed or
  deleted. Empty versions have no row and no stripes (ADR 0001).
- **`shard_objects`:** one row per (version, host, stripe, index), holding
  the account, deterministic object name, exact length, state, and the
  trailer MAC once stored.
  - **States:**
    - `planned`: the object may or may not exist.
    - `stored`: the object exists with the expected length and MAC.
    - `absent`: the object is known not to exist.
  - States only move forward, and rows are never deleted.
- **Triggers:**
  - A shard row's account must belong to its host, and two indexes of one
    stripe never share an account.
  - Rows are inserted only as `planned`, for a staged version.
  - Only a staged version gains `stored` copies.
  - *Amended by ADR 0013 section 3 (migration 0011, M5-2):* a committed
    version also gains rows and `stored` copies through a running mirror
    job for its host, and rows carry an attempt number with at most one
    row per slot that is not `absent`. Since migration 0012 (M5-3, section
    4) a row whose delete was begun is marked `retiring` and no longer
    counts as a copy.
  - **Default acknowledgement:** a version with content cannot become
    `committed` unless one host has every k+m shard of every stripe
    `stored`. This also guards `Namespace::commit_version`.
- **Object name:** `cp-<pool id hex>-v<version>-<salt prefix hex>-s<stripe>-i<index>`.
  The same name always means the same identity and therefore the same bytes,
  because encoding is deterministic. The salt prefix keeps names unique even
  if a restored database reuses a version id.

## 2. Write (`Pool::write`, then `Pool::commit`)

1. **Begin.** A single transaction does all of the following:
   - stages the version;
   - inserts `version_content`, using a fresh salt from the OS generator
     (`getrandom`);
   - reserves capacity (`reserve_in`, ADR 0006);
   - inserts a `planned` row for every shard of every placed host. These rows
     are the durable upload intent and are written before any upload.

   If no requested host can be planned, the error is `NoHostPlaced` and
   nothing is recorded. Accounts without an opened backend count as
   unavailable.
2. **Encode.** For each stripe, a blocking worker encrypts and encodes the
   stripe into k+m staging files. Plaintext reaches it through a bounded
   channel of two 64 KiB chunks. Only ciphertext shard objects are written
   to disk, and staging holds one stripe's objects at a time. Objects are
   identical for every host, so each stripe is encoded once.
3. **Upload.** Each object goes to its planned account on every host still
   able to complete. At most `parallel_transfers` transfers run at once
   (default 8, at most 64), inside the write future; no detached tasks are
   spawned. Each stripe's outcomes are recorded in one transaction:
   - **Success with the exact length:** the row becomes `stored`, with its
     MAC.
   - **Ambiguous outcome** (`UnknownOutcome` or `AlreadyExists`): the pool
     runs `head`.
     - If the object exists with the right length, it is downloaded and
       checked (`verify_shard_object` plus a trailer-MAC comparison). It
       counts as `stored` only if it verifies. Otherwise the row stays
       `planned`.
     - If the object is missing and the backend reports consistent
       listings, the attempt provably stored nothing, so the put is retried
       once.
     - Anything else leaves the row `planned`.
   - **Definite failure:** the row becomes `absent`. The backend contract
     guarantees nothing was published.
   - A host stops receiving shards after its first failed shard. It can no
     longer be complete, and repair is M6. Its rows for stripes it was never
     sent become `absent`.
   - The upload stops early once no host can be complete.
4. **Length.** The body must hold exactly the declared length: a short body
   gives `BodyTooShort`, a longer one `BodyTooLong`.
5. **Result.** If at least one host is complete, the write returns
   `StagedWrite`, which lists per-host counts, blocked hosts and shard
   failures. The version is still invisible. Any failure after staging
   abandons the version and deletes its objects (`WriteAborted`, with a
   cleanup report).
6. **Commit.** One transaction:
   - checks that the version is staged and that some host is complete
     (`NoCompleteHost` otherwise);
   - runs the namespace commit with its precondition;
   - settles capacity: stored shards become observed usage, and
     reservations shrink to shards whose outcome is still unknown.

   On any error nothing changes and the version stays staged; the caller
   retries or abandons. The previous version is untouched until this
   transaction commits, and stays readable as retained history.

## 3. Read (`Pool::read`, `Pool::read_path`)

- **What can be read:** committed versions only, current or retained. A
  range must lie within the version, and the version's key id must be
  loaded (`KeyUnavailable` otherwise).
- **Choosing shards:** each stripe needs any k distinct indexes among its
  `stored` rows. Indexes from different hosts combine, because every host
  stores identical objects. Data indexes are preferred, then hosts in id
  order. Each stored copy is tried at most once.
- **Decoding** (as of M3-1, ADR 0011 section 1):
  - Each source's header and only the rows a window needs are fetched with
    ranged gets into memory, never whole objects into staging.
  - Decoding runs on a blocking worker one window at a time, ahead of the
    sink by a bounded number of windows. Only authenticated plaintext is
    written to the sink. After an error, the sink holds at most a verified
    prefix.
  - Until M3-1, chosen objects were downloaded whole into staging and
    decoded in 1 MiB chunks.
- **When a decode fails:**
  - An error that names an index (identity mismatch, truncation, trailing
    bytes, MAC) drops that source.
  - An unattributed error (frame authentication, padding, codec) triggers a
    whole-object check of every source, and the failing ones are dropped.
    If none fails, the error is returned.
  - The pool then fetches replacements. If fewer than k distinct indexes
    remain, the result is `NotEnoughShards`.

## 4. Cancellation, abandonment, and recovery

- **Dropping a future is not rollback.** A dropped write leaves a staged
  version and rows naming every object it may have created. A blocking
  encode still in progress stops at the end of its stripe, because its
  plaintext channel closes.
- **`Pool::abandon`:**
  - marks the version abandoned, so it can never commit;
  - deletes the objects of its `planned` and `stored` rows, counting a
    missing object as removed;
  - marks each confirmed removal `absent`;
  - shrinks the version's reservations to shards that may still exist.

  Deletes on unreachable accounts are retried by `Pool::cleanup_abandoned`
  and at the next open. Only objects named by the pool's own rows are ever
  deleted.
- **`Pool::abandon_dropped`** (2026-12-21): abandons, while the pool stays
  open, the versions that a dropped writer's `StagedGuard` handed over and
  that are still staged, and removes their staging files. A committed
  version is never touched. ADR 0011 section 5 describes how the server
  runs it.
- **`Pool::open`:**
  - can run once per `MetadataStore` (`AlreadyOpen`), so its recovery never
    races a live write in the same process;
  - clears staging;
  - abandons every version still staged, since no write survives a restart;
    this includes metadata-only versions staged through the namespace API;
  - cleans up abandoned versions;
  - returns a `RecoveryReport`.
- **Crash tests:** process kills (SIGKILL) mid-upload, after upload, and
  after commit are tested. Each leaves exactly the persisted outcome.

## 5. Consequences and open points

- **Whole-object reads (fixed in M3-1):** a range read used to download
  whole shard objects of each stripe it touched, about 96 MiB for a 4 KiB
  read at the default 3+2 geometry. Reads now fetch headers and only the
  needed 64 KiB rows with ranged gets, in bounded memory, reading ahead a
  bounded amount (ADR 0011 section 1). Reads keep going through the server,
  because keys and decoding never leave it.
- **Staging is bounded but not small:**
  - A write stages k+m objects of one stripe: about 160 MiB at the default
    3+2 geometry with 1536 frames per stripe.
  - A read holds nothing in staging, except while attributing a frame
    authentication failure, when it downloads the current sources' whole
    objects to check them (M3-1).

  `frames_per_stripe` lowers both bounds.
- **No deadlines or backoff yet:** a stalled account stalls its write or
  read until the caller drops it. Timeouts, retry with backoff, and health
  state are M6. One retry exists only for a provably absent ambiguous put.
- **Unknown rows are not read:** `planned` rows of committed versions (an
  unknown outcome on a non-complete host) are neither read nor reconciled
  yet. Reconciliation and repair are M6. They stay reserved meanwhile, so
  capacity is counted conservatively.
- **Metadata-only commits:** `Namespace::commit_version` still commits
  versions without content rows (the M1a model). Such versions are not
  readable (`NoContent`). M2/M3 must expose only pool writes to clients.
- **Keys:** the caller supplies the data key (`PoolKeys`). Persisting it in
  a recovery-key envelope, and restoring without the working database, are
  M1b-5.
- **Platforms:** verified on Linux x86_64 only. Windows remains deferred:
  the kill test uses TerminateProcess there, but has not been run.
