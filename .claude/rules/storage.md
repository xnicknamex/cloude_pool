---
paths:
  - "src/storage/**/*.rs"
  - "src/storage.rs"
  - "src/namespace/**/*.rs"
  - "src/namespace.rs"
  - "src/metadata/**/*.rs"
  - "src/metadata.rs"
  - "src/mirrors/**/*.rs"
  - "src/mirrors.rs"
  - "src/jobs/**/*.rs"
  - "src/jobs.rs"
  - "src/health/**/*.rs"
  - "src/health.rs"
  - "migrations/**"
  - "tests/**/*.rs"
---
# Storage and mirror safety

Read ADR 0001 plus the relevant namespace/failure specification. Format and SQL
choices remain implementation decisions; the Rust decision does not select a
new cipher or mean the design is tested. Pin byte-exact decoder fixtures.

Default write ack requires one SAME desired host complete for the whole file
version and a durable metadata commit. Preserve old committed versions on failure.
Count distinct verified indexes of matching versions. Place k+m indexes on
k+m distinct accounts within each host independently; never derive width from
the smallest host or silently co-locate indexes.

Separate inherited desired membership from actual copies and job progress.
Excluded hosts must not be re-created by reconciliation. Copy/verify/commit
before retiring sources. Enforce the remaining-complete-mirror floor, generation
fences, source pins, and concurrency reservations against competing removals.
File deletion, directory policy changes, and host removal are different operations.

Persist empty directories, namespace tombstones, manifests, and recovery keys.
Auth/outage is not proof of data loss. Returning stale accounts cannot resurrect
content. Bound memory/staging/work; never wait on provider I/O in a transaction.
Verify crypto authentication before plaintext. Include full format overhead in
limits, unique nonce/key handling, crash tests, and restore without working state.
Rust Drop/task cancellation is not a durable commit or a rollback mechanism.
