# Rust revision and change record

Date: 2026-12-07. Inputs: the exact supplied `cloude_pool_v2.zip`, the supplied
`cloudpool_rust_assessment.md`, and the owner's explicit request to use Rust and
return updated documents. This is a separate copy; earlier archives are unchanged.

## Decision applied

Rust is now the accepted production language, not a tentative alternative or a
language awaiting another comparison trial. The earlier Go target is superseded
by ADR 0002. Start with one Cargo package containing a library and daemon binary.
The new architecture maps the same responsibilities to Rust modules, with shared
application services, SQLite, bounded work, and embedded admin assets.

## Documents and configuration changed

Updated README, standalone CLAUDE instructions, requirements, concept, architecture,
roadmap, both decisions, access/mount integration details, provider-probe wording,
Claude setup, sources, review, verification, prototype README, and ignore patterns.
Added docs/rust-implementation.md with candidate dependencies, source-provenance
notes, explicit DAV gates, runtime/format rules, and conditional Cargo checks.

Updated all scoped rules to Rust paths and added .claude/rules/rust.md. Revised
the entire pool-change skill, its existing references and metadata, added a Rust
checklist, and expanded the example prompts from eight to twelve. They remain
unexecuted behavioral examples. The complete skill is included in the project
and separately packaged; no third-party framework was installed.

Future production paths use Cargo.toml, Cargo.lock, rust-toolchain.toml, src/,
migrations/, tests/, benches/, and web/. These entries are plans, not empty files
created to simulate progress. Rust build output is ignored; the future lockfile
and toolchain pin must be tracked. The existing CI job remains reference-only.

## Rust assessment findings carried into implementation gates

M1a selects/resolves the actual toolchain and minimal dependencies with target
builds, SQLite version/native requirements, and namespace recovery tests. M1b
retains authenticated framing and adds explicit codec compatibility fixtures and
all decode-subset checks for the proposed small layouts.

M3 must validate upload finalization/length checks, fail-closed unexpected EOF,
atomic overwrite-MOVE, real shared locks, correct availability errors, and a
reviewed patched DAV dependency. Dated release observations are attributed to
the supplied assessment, not represented as a new audit of current versions.

Rust rules require typed IDs, bounded buffers/queues/CPU work, tracked tasks,
cooperative stopping, explicit async commit, and durable operation intent.
Dropping a handle, task abort, and request cancellation are not rollback.
Application code defaults to no unsafe; dependencies still need separate review.
No Rust performance win, security guarantee, or compiled dependency set is claimed.

## Requirements preserved

- M1-M7 remain entirely provider-independent, including mounts, admin, mirrors,
  failure handling, recovery, and performance tests; live adapters/probes start M8.
- One owner still needs browser login; per-device mount credentials are revocable
  and cannot administer accounts or mirror policy. Empty directories persist.
- Browser and mount use one tree. Admin shows actual file host/account/shard copies
  and directory aggregates, distinct from desired coverage and job progress.
- Per-directory/file include/exclude/inherit policies support starting mirrors,
  safe scoped removal, descendant exceptions, stale-job fencing, and cleanup.
- Hosts have independent account counts; 5/8/13 and undersized fixtures remain.
  A chosen stripe still requires distinct accounts, not global host alignment.
- Same-host whole-version acknowledgement, previous-version preservation,
  copy-before-retire, separate account conditions, and recovery protections remain.

The namespace/mirror and account-failure specifications remain byte-for-byte
unchanged. Choosing Rust does not select a different cipher, weaken the proposed
3+2 / 1+2 layouts, or remove unresolved detailed format decisions.

## Source and implementation preservation

The Python adapter source, test file, and package metadata are retained unchanged
under prototypes/python-adapter. Its README now explains the Rust target. The
reference GitHub Actions workflow is unchanged. The obsolete root instruction
file stays absent; its contents were not recreated or imported elsewhere.

No Cargo manifest, Rust source, fake lockfile, runtime dependency, or empty Rust
module tree is introduced. There is no implemented daemon, auth system, namespace
store, codec, WebDAV server, admin UI, mirroring engine, or live provider adapter.

## Verification and next task

See [verification](verification.md) for actually executed static/package/reference
checks, separately from future acceptance gates. No Rust build, mount test,
benchmark, provider experiment, or Claude behavioral evaluation was run.

The next implementation task is **M1a: minimal Rust namespace foundation** using
temporary local data. The language is decided; exact crates and correctness gates
are the work, not permission to move real providers earlier.
