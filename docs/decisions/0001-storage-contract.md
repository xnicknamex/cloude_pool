# ADR 0001 - Write durability, redundancy, mirror policy, and recovery

Status: **proposed detailed storage contract; implementation approval/test vectors
still required**. Updated 2026-12-07 to match explicit owner requirements. Rust is
the selected implementation language; account counts are independent; live providers are deferred.
Those requirements supersede earlier conflicting text, not the unimplemented
cryptographic/SQL details.

## 1. Commit and acknowledgement

A new file version becomes visible only after a durable metadata transaction.
Default acknowledgement requires one SAME desired eligible host to hold every
required k+m shard of every stripe of that version. Record identity/integrity
checks, placements, and durable replication intent before acknowledgement.
Keep the previous committed version until the replacement commits.

For zero-byte files, create a committed version with no data stripes and a
namespace/manifest record; never fabricate dummy data just to satisfy a stripe
counter. Directory operations, empty files, and file renames are metadata commits.
Their cross-host recovery guarantee depends on the explicit manifest/checkpoint
policy; payload mirror counts alone do not prove their remote recovery. The UI
must show this distinction rather than count a vacuous complete host as a backup.

A provider's accepted upload is not a promise of physical persistence beyond its
API guarantees. Validate immediate readability/integrity as supported. Configure
SQLite and localdisk synchronization for a stated crash/power-loss model; do not
silently lower durability for throughput. A client mount's buffered close is not
a server acknowledgement; see [access](../access-and-mounting.md).

One-host acknowledgement intentionally exposes data to loss of that host before
another recoverable copy exists. Stronger acknowledgement can require multiple
complete independent failure domains, but must be an explicit policy. A local
cache or two groups at the same provider do not establish that independence.

## 2. Independent account counts and immutable layouts

Recommended fixed layout: 3+2 for normal files and 1+2 for the retained small-file
threshold. Each host chooses k+m distinct eligible accounts from its own set.
A 5/8/13-account topology is valid; the smallest host must not change encoding.
Reject automatic co-location of different indexes or implicit k/m shrinkage.
An undersized target remains blocked/degraded; existing stripe profiles persist.

Measure capacity per account with byte/object-slot reservations, overhead,
effective size limits, repair headroom, and unknown-versus-unlimited distinctions.
Increasing total account count changes placement choices, not parity width.
Count distinct verified indexes of the same stripe/version during reconstruction.

## 3. Namespace, desired targets, and physical copies

Persist stable directory/file inode IDs, parent relationships, immutable versions,
current-version visibility, and deletion tombstones. Empty directories are real
metadata, not inferred prefixes. Renames never rewrite immutable shard headers.

Per-directory/per-file include/exclude/inherit policies produce desired targets
at a policy generation. Separate those targets from physical copy attempts and
integrity/availability evidence. Track old and replacement copies simultaneously
for drain/repair. Reconciliation must never recreate intentionally excluded hosts.

Persist upload intent/object identity before effects, then reconcile timeouts and
lost replies. Lease jobs, reserve resources, and make retries idempotent. Persist
policy changes and job intent atomically; do not hold SQL transactions over I/O.
See [namespace and mirrors](../namespace-and-mirrors.md) for action semantics.

## 4. Host retirement is not file deletion

Before retiring a host's copies for any affected committed/retained version,
require the configured minimum number of surviving complete mirrors, at least
one by default, and satisfy any independence requirement. Readable mixed-host
fragments alone do not meet that complete-mirror condition. Require adequate
current verification, protect namespace recovery records, and retain read/repair
pins. If the condition fails, reject or block; do not delete last sources.

Serialize/fence concurrent retirements and recheck policy generation before each
side effect. Track offline cleanup without pretending erasure is complete.
Explicit file deletion instead tombstones the logical object under its retention
policy. No casual force-delete-last-copy bypass is part of the initial design.

## 5. Versioned format and bootstrap recovery

Specify pool/file/version/stripe/index identity, k/m, padding, plaintext/ciphertext
lengths, authenticated framing, checksums, and format version. Include headers,
tags, and framing in object-size checks. Use maintained AEAD primitives, unique
nonces per key, and authenticated identity/length metadata. Pin encoding/matrix
parameters and versioned fixtures so library upgrades preserve decoding.

Define a separately recoverable envelope with KDF parameters/salt, key identifiers,
wrapped keys, and checkpoint discovery. Provider access or reauthentication must
be possible without a circular dependency on credentials inside the lost backup.
Keep owner password reset separate from data-key recovery.

Shard scans are salvage evidence, not full committed namespace recovery. Protect
empty directories, renames, deletions, policies, and retained versions with
versioned authenticated checkpoints/manifests and tested restore procedures.
Document the recovery point of periodic snapshots. Invalidate old web sessions
and device credentials during restore; a stale backup must not undo revocation.

## 6. Failure and reclamation

Treat auth, reachability, quota, lifecycle, and per-copy integrity separately.
An expired account is not erased data, a full account can read, and a partial
listing is not evidence for garbage collection. Default temporary-outage action
is bounded retry/fallback/notification, not immediate mass rebuild.

Copy and verify replacements, commit their metadata, then retire sources after
liveness and policy checks. GC needs positive ownership, tombstone/version state,
a grace policy, and no active pins/ambiguous attempts. Never purge unrelated
account trash. Returning accounts must not resurrect stale or excluded content.
See [failure handling](../failure-handling.md).

## Acceptance gate

Require tests for same-host whole-file commit, overwrite crashes, empty namespaces,
any-k reconstruction, duplicate-index rejection, nonce/identity/length failures,
5/8/13 and undersized topologies, auth revocation versus commit, policy inheritance,
concurrent removals, stale jobs, ambiguous uploads, returning accounts, and restore
with no working DB/keyfile. Passing reference adapter tests does not satisfy this
contract. Exact format, DDL, dependency versions, and operational timing remain
bounded implementation tasks rather than implied owner-approved details.
