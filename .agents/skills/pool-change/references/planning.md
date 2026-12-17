# Planning workflow

1. Read the actual requirements and roadmap. Distinguish owner requirements,
   recommended implementation defaults, open details, and existing code.
2. Select the smallest independently testable slice. Slices are GitHub
   issues labeled `slice` in the current milestone (`docs/handoff.md`
   section 6): take the lowest open one whose dependencies are closed, and
   assign it before starting so no second agent takes it. A slice that is
   too big for one commit is split by commenting on its issue, not by editing
   status into the docs. Rust is selected; do not reopen comparison.
3. Keep all storage accounts simulated through M7. Later HTTP/TLS/mount tests
   can use loopback without contacting a cloud provider.
4. Name files and responsibility boundaries; do not generate empty architecture
   packages or extend the Python reference into production. Specify typed input,
   output, errors, resource limits, acceptance tests, and excluded work.
5. For storage changes, state the same-host commit rule, immutable profile,
   per-host distinct accounts, metadata recovery, and last-copy protection.
6. For access/namespace changes, state the owner/device auth boundary, directory
   persistence, shared browser/DAV semantics, inherited policy, and conflict rules.
7. Sequence behavior test, minimal code, focused check, full check, and failure/
   restart cases. For Rust use formatting, Clippy, and locked tests once Cargo
   files exist; record untested targets. Do not claim a lockfile is a sandbox.
8. Save only when asked/authorized to edit; use docs/plans for substantive plans.

Output: goal/non-goals; evidence/status; decisions; files; steps with acceptance
checks; migration/rollback; remaining risks and definition of done. Never mark
M1-M7 complete based on written cases. Do not skip untested Windows/mount gates.
