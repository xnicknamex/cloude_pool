# Claude Code setup

Updated 2026-12-07. This is for Claude Code working inside the repository.
The root `CLAUDE.md` is standalone; no secondary root instruction file is imported.
Detailed designs are linked for on-demand reading, not imported into every session.

| Location | Role |
|---|---|
| `CLAUDE.md` | Actual status, current commands, required boundaries, document map |
| `.claude/rules/rust.md` | Ownership, tasks, bounded resources, dependencies, and Rust checks |
| `.claude/rules/hosts.md` | Rust/backend contract, local-only phase, provider safety |
| `.claude/rules/storage.md` | Commit, unequal counts, policy/retirement safety |
| `.claude/rules/access.md` | Browser and device auth, DAV, namespace safety |
| `.claude/skills/pool-change/` | On-demand plan, adapter, and review workflows |
| `docs/` | Requirements, architecture, acceptance plans, evidence |
| `src/`, `migrations/`, `tests/` | M1a Rust package: config, metadata store, namespace |

Claude documents project instructions, scoped rules, and project skills; see
[sources](sources.md). Keep this repository's rules project-local. Do not place
its storage/security choices in global instructions for unrelated projects.

## Start a fresh session

Open Claude Code at the repository root. Inspect loaded instructions with
`/memory` and check available commands/skills in the installed version. A fresh
session helps avoid continuing with superseded instructions. Remove stale
personal/project memory that still insists on Go/Python as production, equal
account counts, or provider-first implementation. The project files are the source of truth.

First task:

```text
/pool-change plan M1a: minimal Rust namespace foundation.
Read docs/requirements.md, docs/roadmap.md, docs/architecture.md,
and the relevant parts of docs/rust-implementation.md.
Rust is selected; do not reopen the language comparison.
(Historical M1a prompt; M1a is delivered. Plan M1b next, see README.)
Plan one Cargo package with library/daemon, a pinned toolchain and lockfile,
SQLite migrations, typed inode IDs, nested/empty directories, atomic operations,
path validation, and focused restart/snapshot-restore tests.
Keep all data temporary and local. No real providers, probes, UI framework,
or empty future-package scaffolding. Name the files and acceptance tests.
```

Then authorize only the bounded implementation slice, require focused/full test
output, and run `/pool-change review` separately. Advance milestones only with
execution evidence. No command in the archive claims a working Rust application.
The removed Python reference tests never validated
future Rust auth or filesystem code.

## Included skill

`pool-change` selects plan, adapter, or review references. Rust implementation
and access/namespace checklists are loaded only when relevant. The skill's
12 evaluation prompts are examples, not behaviorally executed results.
`adapter` means local contract work before M8; a provider comparison is read-only research and never
authorizes credential access or cloud traffic. Production adapters wait until
the late gate unless the owner explicitly revises the milestone order.

The `agents/openai.yaml` inside the skill is packaging/UI metadata, not imported
project instructions. Claude uses `SKILL.md`. The skill has no required connector,
MCP server, hook, automatic installer, or third-party skill dependency. Example
evaluation prompts are supplied but have not been behaviorally run in Claude.

## GitHub references from the previous review

The earlier review inspected `anthropics/skills`, the repository instruction
files in `anthropics/claude-code` and `base/base`, and the planning/verification
skills in `obra/superpowers`. Retain the useful ideas: repository-specific facts,
small testable tasks, and fresh verification. Their runtime conventions and
multi-skill frameworks are not dependencies of this project. Links remain in
[sources](sources.md) as prior-review references, not a claim of a new code audit.

## Enforcement versus instructions

Project instructions are guidance, not access control. Use permission controls,
process isolation, and restricted test networking as appropriate. Do not enable
broad permission bypass, install agent bundles, or put credentials in the checkout
to make the workflow easier. Ignore rules are not a secret-reading sandbox.
