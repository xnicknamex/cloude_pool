# cloude_pool

A planned, authenticated, single-owner filesystem that pools accounts within
cloud providers and mirrors selected files/directories across providers.
Linux and Windows mounting, a directory browser, placement visibility, and
per-file/per-directory mirror controls are core requirements, not later polish.

## Use this revision

Extract into a fresh directory. Overlaying a ZIP onto the old checkout will not
remove deleted files or the old root source tree; apply the documented moves and
deletions explicitly when updating an existing Git checkout.

## Implementation status

**Rust is the owner-selected production implementation language. Milestone M1a
(Rust foundation and persistent namespace) is implemented; this is not yet a
working storage service.** One Cargo package (library plus `cloude_pool`
binary) provides validated local configuration, a SQLite metadata store with
migrations and snapshots, and a persistent namespace: real and empty
directories, create/list/stat/move/rename/delete, file metadata, and staged or
committed file versions. M1b is in progress: its first slice, the storage
format (encrypted frames, erasure-coded shard objects, byte-exact fixtures), is
implemented as a library module, and so is the second: a host/account
registry, the storage-account contract, local-disk accounts, and a fault
wrapper for tests ([ADR 0005](docs/decisions/0005-accounts-and-backends.md)),
the third: per-host shard placement with durable capacity reservations
([ADR 0006](docs/decisions/0006-placement-and-reservations.md)), and the
fourth: the content write/read path as a library service, which stores
encrypted, erasure-coded files on local accounts, commits once one host is
complete, and reads exact byte ranges
([ADR 0007](docs/decisions/0007-write-read-path.md)), and the fifth: a data
key in a key file with an offline recovery key, encrypted metadata
checkpoints to a local directory and/or chosen accounts, and restore into an
empty state directory with only the recovery key
([ADR 0008](docs/decisions/0008-keys-and-backups.md)). M2 is implemented (Linux
only): owner login with Argon2id, browser sessions, revocable per-device mount
credentials, and a check that a revoked credential cannot commit a write
([ADR 0009](docs/decisions/0009-owner-auth-and-devices.md)), and an HTTPS
server (`serve`) with default-deny routing, session/CSRF/Origin checks,
device Basic authentication on `/dav`, a minimal page to create and revoke device credentials and end
sessions, and the owner's PEM certificate or a generated self-signed one
([ADR 0010](docs/decisions/0010-https-service.md)). The binary has `serve`,
`init-keys`, `restore`, `init-owner`, and `reset-password` commands; backups
are configured and started through the library API until the admin UI
exists. Logins are rate-limited per client address and overall, without
permanent lockout. M3 has begun: file reads now fetch only the rows a
range needs, with bounded read-ahead, and the namespace has the operations
WebDAV needs (persistent locks bound to the creating credential and shared
with every write path, atomic replacement of directories, server-side copy,
ETags and preconditions). `serve` now answers WebDAV on `/dav` with its
own handler: listing, reading with ranges, uploading (committed only after
the whole body arrived), folders, copy, move, delete, and persistent locks
([ADR 0011](docs/decisions/0011-webdav-and-mounts.md)); until `init-keys`
has run, `/dav` answers 501. rclone v1.76.0 mounts were tested on Linux,
and on Windows 11 with WinFsp against the server in WSL2, with local test
accounts over loopback (M3-4; the setup and the Windows limits are in
[access and mounting](docs/access-and-mounting.md) section 6). The server's
test suite also passes on Windows; no mount has been made against a server
running on Windows yet. `add-local-account` adds a
local folder as a simulated account of a host (5 per host for files, 3 for
small ones). Names are case-insensitive, and a change that names an
existing entry in another case is refused. A new host stores nothing until its
mirroring offer is confirmed on its admin page. Mirror policies, previews, and
jobs exist on the branch `m5-mirrors`. Cloud adapters are not implemented. Planned filenames and API routes are not existing code. See
[ADR 0003](docs/decisions/0003-namespace-foundation.md) for M1a decisions and
[ADR 0004](docs/decisions/0004-storage-format.md) for the storage format.

**Hoster plugins (the boundary exists, no hoster yet).** Real cloud hosters
will be build-time Rust plugins from external repositories:
- the operator selects them individually and compiles them into the server
  with a small deployment crate;
- adding a hoster changes no core source;
- the server never downloads or builds plugins.

See [ADR 0012](docs/decisions/0012-hoster-plugins.md). Since M4-0a the
backend contract is the `cloude_pool_backend` SDK crate (`backend/`, with a
reusable contract suite), localdisk is the built-in plugin, and the command
line is `cloude_pool::cli::run(plugins)`. Localdisk is still the only
backend in this repository. Accounts of other plugins can be stored and are
opened one by one; one that cannot be opened is reported with its reason, and
`serve` continues with the others (M4-0b). `cloude_pool plugins` lists the
plugins of a build, and `serve --plugins` enables only some of them. No command
or page adds accounts of other plugins yet.

The earlier Python adapter prototype has been removed at the owner's request
(its directory was already empty when inspected). CI runs Rust checks only.

## Development order

Build and test the whole provider-independent product against local simulated
hosts first: namespace and durable storage, authentication, browser administration,
mounting, mirroring, account outages, recovery, and performance/resource limits.
**Real provider plugins, live credentials, cloud uploads, and live probes start
only at M8, after the M7 local acceptance gate,** and real provider plugins are
built in separate repositories. External dependency downloads
are development tooling, not permission to contact storage providers.

Hosts can have different numbers of accounts. Mirror placement is evaluated per
host and per stripe; the smallest host must not resize the whole pool. The
existing 3+2 / small-file 1+2 intent remains a proposed fixed-layout default.

## Documentation

- [Requirements and traceability](docs/requirements.md)
- [Revised concept](docs/concept.md)
- [Rust architecture and module boundaries](docs/architecture.md)
- [Rust dependencies, integration checks, and tooling](docs/rust-implementation.md)
- [Offline-first roadmap](docs/roadmap.md)
- [Authentication and mounting](docs/access-and-mounting.md)
- [Running the server](docs/operating.md)
- [Directories, admin display, and mirror controls](docs/namespace-and-mirrors.md)
- [Account and host failure handling](docs/failure-handling.md)
- [Proposed storage contract](docs/decisions/0001-storage-contract.md)
- [Accepted language decision](docs/decisions/0002-language.md)
- [M1a namespace foundation decisions](docs/decisions/0003-namespace-foundation.md)
- [Storage format v1](docs/decisions/0004-storage-format.md)
- [Accounts and backends](docs/decisions/0005-accounts-and-backends.md)
- [Hoster plugins (proposed design)](docs/decisions/0012-hoster-plugins.md)
- Later decisions: [placement](docs/decisions/0006-placement-and-reservations.md),
  [write/read path](docs/decisions/0007-write-read-path.md),
  [keys and backups](docs/decisions/0008-keys-and-backups.md),
  [owner auth and devices](docs/decisions/0009-owner-auth-and-devices.md),
  [HTTPS service](docs/decisions/0010-https-service.md),
  [WebDAV and mounts](docs/decisions/0011-webdav-and-mounts.md)
- [Handoff: current state and next step](docs/handoff.md)
- [Late-stage provider probe](docs/provider-probe.md)
- [Claude Code setup](docs/claude-code.md)
- [Change record](docs/review.md), [sources](docs/sources.md), and
  [verification](docs/verification.md)

## Start with Claude Code

Open this repository root in Claude Code and use:

```text
Read docs/handoff.md, then: /pool-change plan the next step.
```

`docs/handoff.md` names the current state and the next slice.

The root `CLAUDE.md` is standalone. Scoped rules and the complete project skill
are under `.claude/`. Detailed designs are read on demand, not imported into
every session.

## Verification commands

The toolchain is pinned in `rust-toolchain.toml` and `Cargo.lock` is committed.
The repository is a workspace of the core and the backend SDK, so the checks
take `--workspace`:

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
cargo run -- --state-dir /absolute/path/to/existing/state-dir \
  [--read-connections 4]
```

Without a subcommand, the binary takes the exclusive state-directory lock (a
second process on the same directory is refused), opens and migrates the
metadata database, prints the linked SQLite and schema versions, and exits.
`serve` runs the HTTPS service; `--help` lists the commands. `cargo deny
--locked --workspace check` and `cargo audit` are part of the full gate (`CLAUDE.md`). Results
actually obtained are recorded in [verification](docs/verification.md). Never
claim a mount, authentication, or recovery test passed because its acceptance
criteria are written down.
