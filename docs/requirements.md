# Requirements and traceability

Revision: 2026-12-07. Basis: the inspected `cloude_pool_v2.zip`, the supplied
Rust assessment, and the owner's explicit Rust selection. Owner requirements
supersede conflicting older descriptions. Language selection is accepted;
detailed storage-format and dependency choices remain implementation work.

## Owner requirements

| ID | Requirement | Design / acceptance location |
|---|---|---|
| U1 | Use standalone Claude instructions; remove the retired cross-agent file and its content | Root instructions; repository audit |
| U2 | Do everything that does not require real cloud hosts first; real usage/uploads late | M1-M7 local; M8 provider work; M9 live acceptance |
| U3 | Hosts do not need the same account count | Per-host placement; 5/8/13-account fixture and undersized host tests |
| U4 | One owner, but access is restricted by login or equivalent authentication | Access specification; M2 |
| U5 | Authentication also works when mounting the pool | Per-device DAV credentials; M3 Linux/Windows mount tests |
| U6 | Real directory structure, with files/directories in the admin display | Namespace specification; M1 and M4 |
| U7 | Admin shows the hosts/accounts used by a file or directory | Placement drill-down and directory aggregates; M4-M5 |
| U8 | Start mirroring to a missing host; remove a host for a file or directory | Inherited target policy, repair action, safe removal; M5 |
| U9 | Plan for unavailable accounts | Failure table and deterministic failure tests; M6 |
| U10 | Use Rust for the production application | Accepted ADR 0002; one Cargo package; Rust integration gates; no unsupported performance claims |

## Retained intent from the inspected plan

Keep one daemon, SQLite, no external queue, parity within each host, identical
shard bytes across mirrors, encrypt-then-encode, and a default server write
acknowledgment after one specific host holds the entire file version. Keep
Linux/Windows mounting through WebDAV and rclone as the initial client target.
The user did not ask to discard the 3+2 normal-file / 1+2 small-file intent.

The requested per-path mirror controls refine the old all-host mirror policy:
all hosts may be the root default, but a directory or file can override it.
No equal-count constraint remains. Arbitrary host counts do not remove a chosen
stripe layout's minimum distinct-account requirement.

## Design choices supplied by this revision, not extra user claims

Rust is explicitly chosen by the owner, not merely recommended by this revision.
Recommended implementation defaults remain browser password/session auth plus
per-device DAV app passwords; explicit mirror-policy inheritance; fixed layout independent of host count;
conservative host-removal checks; and local fault simulation before live adapters.
These are concrete implementation defaults in the revised plan. Cryptographic
format, timeout values, exact SQL DDL, dependency versions, and destructive data
loss overrides still require their own reviewed implementation decisions.

## Current implementation boundary

M1a (2026-12-07) implements the Rust package, SQLite metadata store, and
persistent namespace (U6 directory structure, without the admin display), with
file versions that have no content storage. The Python prototype and its CI were
removed at the owner's request (ADR 0003). U2-U5 and U7-U9 are not implemented. See
[verification](verification.md) for checks actually executed.
