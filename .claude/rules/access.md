---
paths:
  - "src/auth/**/*.rs"
  - "src/auth.rs"
  - "src/http/**/*.rs"
  - "src/http.rs"
  - "web/**"
  - "tests/**/*.rs"
---
# Authenticated owner, browser, and mounts

Read docs/access-and-mounting.md and docs/namespace-and-mirrors.md. One owner is
not anonymous access. Browser sessions and revocable per-device DAV credentials
are separate; device credentials cannot edit mirror policy or administer accounts.
Require TLS outside explicit loopback development, protect every DAV method,
and return auth errors rather than browser redirects to mount clients.

Enforce authorization server-side, CSRF/Origin, read-only capability, revocation
at final commit, secret-safe logging, and escaped filenames. Restore must not
revive credentials. Keep canonical permission/revocation state in transactional
metadata, not mutable browser-session flags. Bound password verification.

Use shared namespace/storage services for admin and mounted access, including
empty directories, overwrite visibility, ETags, lock checks, and safe moves.
Pass DAV-1 through DAV-5 in docs/rust-implementation.md: explicit finalization,
length/error propagation, no zero-filled short reads, atomic replacement, real
locks, and correct availability errors. WebDAV is an own handler (ADR 0011),
so DAV-6 (a patched dav-server release) no longer applies.

Rclone cache acceptance is not server commit or cloud durability. Revocation does
not erase downloaded plaintext. Record Linux and Windows results separately;
never claim mount/security acceptance from a reference adapter test.
