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
committed file versions. File content storage, login, the HTTP/WebDAV server,
admin UI, mirroring, and cloud adapters are not implemented. Planned filenames
and API routes are not existing code. See
[ADR 0003](docs/decisions/0003-namespace-foundation.md) for M1a decisions.

The earlier Python adapter prototype has been removed at the owner's request
(its directory was already empty when inspected). CI runs Rust checks only.

## Development order

Build and test the whole provider-independent product against local simulated
hosts first: namespace and durable storage, authentication, browser administration,
mounting, mirroring, account outages, recovery, and performance/resource limits.
**Real provider adapters, live credentials, cloud uploads, and live probes start
only at M8, after the M7 local acceptance gate.** External dependency downloads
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
- [Directories, admin display, and mirror controls](docs/namespace-and-mirrors.md)
- [Account and host failure handling](docs/failure-handling.md)
- [Proposed storage contract](docs/decisions/0001-storage-contract.md)
- [Accepted language decision](docs/decisions/0002-language.md)
- [M1a namespace foundation decisions](docs/decisions/0003-namespace-foundation.md)
- [Late-stage provider probe](docs/provider-probe.md)
- [Claude Code setup](docs/claude-code.md)
- [Change record](docs/review.md), [sources](docs/sources.md), and
  [verification](docs/verification.md)

## Start with Claude Code

Open this repository root in Claude Code and use:

```text
/pool-change plan M1b: format and local data plane.
Read docs/requirements.md, the M1b section of docs/roadmap.md, ADR 0001,
ADR 0003, and docs/rust-implementation.md sections 4-6.
Build on the existing src/metadata.rs and src/namespace/ (staged/committed
file versions). Resolve the storage-format decisions before coding.
Use temporary local data and localdisk accounts only. No real providers.
State what exists and what this slice would implement before changing code.
```

The root `CLAUDE.md` is standalone. Scoped rules and the complete project skill
are under `.claude/`. Detailed designs are read on demand, not imported into
every session.

## Verification commands

The toolchain is pinned in `rust-toolchain.toml` and `Cargo.lock` is committed:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo run -- --state-dir /absolute/path/to/existing/state-dir \
  [--read-connections 4]
```

The binary takes the exclusive state-directory lock (a second process on the
same directory is refused), opens and migrates the metadata database, prints
the linked SQLite and schema versions, and exits; there is no network service yet. Results
actually obtained are recorded in [verification](docs/verification.md). Never
claim a mount, authentication, or recovery test passed because its acceptance
criteria are written down.
