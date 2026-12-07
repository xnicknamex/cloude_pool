# Access, mount, and directory checklist

Read docs/access-and-mounting.md and docs/namespace-and-mirrors.md when present.
Do not invent application support merely from a WebDAV library's feature list.

Check browser session/password handling, TLS, CSRF/Origin, safe filenames/HTML,
revocable per-device credentials, read-only/read-write enforcement, and no mount
credential access to admin/mirror/account APIs. Protect every DAV method; return
401/403 rather than an HTML redirect. Fence revocation versus final write commit.

Check nested/empty directories, stable inode IDs, shared admin/mount tree, both
MOVE/COPY paths, portable naming, ETags, lock semantics, safe atomic saves,
explicit async finalization and body-length validation, and version-pinned reads.
Pass Rust DAV gates: no zero-filled short reads, atomic overwrite-MOVE, real locks,
correct availability errors, and a dependency reviewed for current advisories.
Cross-policy moves follow safe existing policy without granting policy-edit rights.

Show actual account placements and directory aggregates separately from intended
targets, complete mirrors, readability, and job status. Starting a missing mirror
adds intent/backfill; removing it changes policy and uses safe delayed cleanup.
An intentionally excluded host is not an automatic repair target.

Distinguish client cache writes, server commits, and remote protection. Revocation
cannot erase cached plaintext. Record Linux and Windows tests separately; a local
adapter round trip is not a mount/security test. Require fault/race cases alongside
happy paths and use only simulated hosts until the late provider phase.
