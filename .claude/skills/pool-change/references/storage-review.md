# Storage review workflow

Read actual changed source/tests and the matching requirements/decisions. Use a
Git diff only when a real baseline exists; otherwise state the compared scope.
Do not modify code or access live state unless requested.

Check:
- Commit: one same desired host complete for the whole version, metadata/job
  intent durable, overwrite preservation, empty-file/namespace metadata semantics.
- Layout: 5/8/13-account hosts independent; stored k/m fixed; no silent co-location;
  distinct verified indexes, not duplicate copies; capacity and repair reserves.
- Format: authenticated identity/length, nonce uniqueness, corruption handling,
  complete object-size arithmetic, stable codec fixtures across library changes.
- Policies: include/exclude/inherit, explicit descendant exceptions, new children,
  root additions, same/cross-policy moves, desired state distinct from copies.
- Retirement: complete surviving mirrors satisfy the floor; verified replacements,
  source pins, generation fences, stale jobs, and concurrent removal reservations.
- Failures: auth/reachability/quota/lifecycle separate; no rebuild storm for logout;
  positive missing-object evidence; graceful blocked repair with no spare account.
- Recovery: lost DB/keyfile, checkpoints/tombstones, empty dirs, stale returning
  accounts, no resurrection, no reinstatement of revoked credentials.
- Resources: bounded buffers/staging/queues/transfers; no I/O inside SQL
  transaction; idempotent jobs and ambiguous-success reconciliation.
- Rust: tracked tasks and bounded CPU/decoder work; explicit async finalization;
  Drop/cancel/abort is not rollback; no whole-file clones to evade ownership errors.
- Protocol: DAV-1 through DAV-6, correct error mapping, and fail-closed short reads;
  exact selected release source, not a different development branch.

Report findings by severity with concrete source locations and suggested tests.
Separate verified defects from design concerns/unknowns. Passing the reference
Python tests does not establish any production Rust, auth, mount, or cloud behavior.
