# Requirements and traceability

Revision: 2026-12-07; U11-U14 added 2026-12-09 (hoster plugins, ADR 0012). Basis: the inspected `cloude_pool_v2.zip`, the supplied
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
| U10 | Use Rust for the production application | Accepted ADR 0002 (one package through M3; since M4-0a a core-plus-SDK workspace, ADR 0012 decision D1); Rust integration gates; no unsupported performance claims |
| U11 | Hosters are build-time Rust plugins, selected individually from multiple independent sources; real hosters live outside the core repository | ADR 0012 sections 4-9; M4-0a; M7 composition tests; M8 external plugins |
| U12 | A new compatible hoster needs no core source change; no single official hoster repository | ADR 0012 sections 4, 8; M7 "no core diff" test |
| U13 | The server never downloads, builds, or updates plugins and needs no Rust compiler; runtime configuration only enables compiled plugins | ADR 0012 sections 8-9; M4-0b `--plugins` |
| U14 | A missing, disabled, or incompatible plugin never implies data loss, deletes nothing, and triggers no repair storm; unrelated startup recovery still runs | ADR 0012 section 14; M4-0b, M6, M7 |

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
removed at the owner's request (ADR 0003). M1b-1 adds the storage format
(ADR 0004); M1b-2 adds the host/account registry with independent account
counts per host (the U3 data model, without placement) and local simulated
accounts with fault injection (groundwork for U9; ADR 0005). M1b-3 adds
per-host placement and durable capacity reservations: 5/8/13-account hosts
each place 3+2 locally, and undersized hosts are reported blocked, never
narrowed (U3 placement; ADR 0006). M1b-4 stores and reads file content on
those local accounts: one complete host acknowledges a write, reads combine
indexes across hosts and bypass damaged shards (U9 groundwork without health
state or repair; ADR 0007). M1b-5 keeps the data key in a key file with an
offline recovery key and backs up encrypted metadata checkpoints to a local
directory and/or chosen accounts, restorable into an empty state directory
(ADR 0008; scheduling and the settings page come later). M2-1 adds owner
login, sessions, and revocable read-only/read-write device credentials as a
library, with revocation checked at the final commit (ADR 0009). M2-2
serves HTTPS only (owner PEM or generated self-signed certificate) with
default-deny routing, owner-session/CSRF/Origin checks, device Basic
authentication and read-only enforcement on `/dav`, and a minimal
device/session page. M2-3 adds login rate
limits per source and globally and the secret-free log check, which completes
the M2 gate (ADR 0010). U4's authentication boundary therefore exists, but
nothing behind it serves files or pool data yet. M3-2 adds, as a library,
persistent locks shared by every write path, revocation checked at every
namespace change, atomic directory replacement, server-side copy, and ETags
(ADR 0011 section 2). M3-3 puts the WebDAV handler on them (ADR 0011
section 3): U4's mount path now serves files over `/dav`. M3-4 tested it
with real rclone mounts on Linux and Windows (ADR 0011 section 4); the
server's tests pass on Windows. U11-U14 (hoster plugins) are designed in
ADR 0012. M4-0a implemented the build-time part: the backend SDK crate,
`PluginSet`, localdisk as the built-in plugin, and the command line in the
library. Since M4-0b-2 the registry stores accounts of any plugin, and one
that cannot be opened is unavailable with a reason (U14, tested with
synthetic plugins); `serve --plugins` enables only some of the compiled
plugins (U13). U2,
U5, U7, and U8 are not
implemented, and
U3/U9 behavior beyond that is not either. See
[verification](verification.md) for checks actually executed.
