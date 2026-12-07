# Rust implementation checklist

Read docs/rust-implementation.md and docs/architecture.md in the project when
present. Treat Rust as accepted, not a provisional comparison. Verify actual code
status; a standalone copy of this skill does not contain the application.

Begin with one Cargo package containing a library and daemon. Add modules only
with working behavior. Pin a supported toolchain, generate/commit the lockfile,
and check exact dependency APIs, features, licenses, advisories, and native
requirements. Candidate crates are not a compiled compatible set.

Use typed IDs and explicit outcomes. Preserve separate auth/reachability/quota/
lifecycle states. Stream/stage large objects and bound all queues, decoder work,
CPU tasks, password hashing, and transfers. Track tasks and cooperative stopping;
a dropped handle or cancelled request is not a rolled-back upload.

Use explicit async finalization/commit, short transactions, and durable job
intent. Default to no unsafe application code, but review dependency/native
boundaries. Do not solve compiler errors with unbounded clones, detached tasks,
blanket shared mutexes, or disabled checks.

Carry DAV finalization, short-read integrity, atomic replacement, real locks,
error mapping, and patched-dependency gates into tests. Review the selected
release, not moving main. Preserve codec fixtures and the existing storage policy;
choosing Rust does not select a different cipher, layout, or acknowledgement rule.

After code exists run focused tests, cargo fmt, Clippy, and full locked tests;
report exact commands/results and unsupported/unrun targets. Use advisory/license
and fuzz tools only when configured. --locked is not a network sandbox. Keep
runtime tests local and real providers behind M8. Distinguish planned cases from
executed evidence; do not use the historical Python suite to claim a Rust pass.
