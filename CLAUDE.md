# cloude_pool: Claude Code

## Actual state and selected language

Rust is the owner-selected production language (ADR 0002). Start with one Cargo
package containing a library and daemon binary; no mixed-language sidecar.
M1a exists: the Cargo package (`src/config.rs`, `src/state.rs`, `src/metadata.rs`,
`src/namespace/`; one daemon process per state directory, enforced by a lock), the SQLite migrations, and the persistent namespace with a
file-version model that has no content storage. Decisions: ADR 0003. The Python
prototype has been removed. Content storage, auth, HTTP/WebDAV, the admin UI,
mirrors, and providers do not exist. Do not report them as working.

## Checks

Toolchain is pinned in `rust-toolchain.toml`; keep Cargo.lock under version control.

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo deny --locked check      # advisories, licenses, sources (deny.toml)
cargo audit                    # optional second RustSec check
```

Tools: cargo-deny 0.22.3 and cargo-audit 0.23.0 (`cargo install --locked`).
The first build needs network access for crates and a C compiler for the
bundled SQLite. Tests use temporary local folders only. CI
(`.github/workflows/rust.yml`) targets Linux and Windows; the local runs were
Linux only.

## Requirements and implementation order

Read `docs/requirements.md` and the relevant part of `docs/roadmap.md`.
M1-M7 use local simulated accounts with the actual namespace/storage, auth,
WebDAV/mounts, admin UI, mirroring, failure, and recovery logic. Do not implement
real provider integrations or run live probes before M8 unless the owner
explicitly changes that roadmap. No live credentials in local tests.

One owner still requires login. Browser sessions and revocable per-device DAV
credentials are distinct; a mount credential never grants management access.
Directories, including empty ones, are real namespace objects. Browser and
mount share services. Mirror membership is inherited per directory/file;
desired membership, physical copies, and job status are separate state.
Hosts may have unequal account counts. Never resize from the smallest host
or co-locate different indexes to conceal insufficient accounts.

## Read on demand

- `docs/architecture.md`: Cargo/module map and dependency direction.
- `docs/rust-implementation.md`: candidate crates, async ownership, DAV gates, checks.
- `docs/access-and-mounting.md`: auth, mounts, cache/durability boundaries.
- `docs/namespace-and-mirrors.md`: directory/admin behavior and safe retirement.
- `docs/failure-handling.md`: outage states, repair, reconciliation, and tests.
- `docs/decisions/`: accepted language and proposed detailed storage decisions.
- `docs/provider-probe.md`: late-stage, explicitly authorized experiments.

## Implementation and state boundaries

Preserve the previous version until replacement commits. Default ack requires
one SAME host complete for the whole version plus durable metadata. Count
verified distinct indexes. Retire only after surviving complete mirrors satisfy
the protection floor; policy changes and stale jobs cannot delete last sources.
A cached local mount write is not a server commit or a cloud durability receipt.

Keep buffers, queues, CPU work, transfers, and staging bounded. Use explicit
async finalization and tracked cancellation; Drop, task abort, and request
cancellation are not commits or rollbacks. Default to no unsafe application
code; do not evade ownership checks with blanket clones or shared mutexes.

Never read live secrets, send provider traffic, install third-party skills,
commit, push, or delete remote data without explicit authorization. Instructions
are not an enforced network/security sandbox. For authorized changes, add
behavior/failure tests, run actual focused/full checks, and report untested
platforms. The `/pool-change` skill provides plan, adapter, and review workflows.
