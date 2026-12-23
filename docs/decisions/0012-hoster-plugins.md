# ADR 0012 - Build-time hoster plugins

Status: **owner decisions accepted (2026-12-09); M4-0a implemented
(2026-12-10; section 18) and M4-0b (2026-12-17, the last two slices on
Linux only so far; sections 8, 10, 11, 14); the rest proposed, not
implemented.**
- Revision 2 (2026-12-10) answers an independent review of `src/` and
  `migrations/`. It covers the migration procedure, the static backend
  set, consistency semantics, storage identity, the credential lifecycle,
  and startup recovery.
- Both revisions changed documentation only. Their experiments used
  temporary files outside the repository and one temporary test file that
  was deleted (`docs/verification.md`).
- M4-0a (2026-12-10) implemented sections 4-6 and 8 as far as section 18
  assigns them: the `cloude_pool_backend` SDK in `backend/`, `PluginSet`,
  localdisk as the built-in plugin, and `cloude_pool::cli`. No migration,
  storage format, or external dependency changed. Where the code differs
  from the illustrative shapes here, section 18 says so.
- M4-0b-1 (2026-12-17) implemented migration 0008 (section 11, "As
  implemented").
- M4-0b-2 (2026-12-17) implemented per-account opening with reasons
  (section 14, "As implemented").
- M4-0b-3 (2026-12-17) implemented `--plugins` and the plugin listing
  (section 8) and the provider-account confirmation (section 10).
- The decisions in section 2 are the owner's; everything else here is a
  proposal for the slices in section 18.
- The owner decided D1-D6 on 2026-12-10 (section 20). One part of D2 is
  still open: SDK publication and license, before third-party plugins.

Supersedes in part:
- ADR 0002: the "one Cargo package" rule. The core repository becomes a
  two-package workspace (core plus the backend SDK; decision D1, accepted
  2026-12-10).
  Deployments are separate packages. The one-daemon, one-process runtime
  is unchanged.
- ADR 0005: real provider adapters move out of `src/hosts/` into external
  repositories. The `Backend` trait and its types move into the SDK crate.
  The closed `AccountBackend` enum and the `backend IN ('localdisk')`
  constraint become generic (sections 10-11).

The implementation and verification records of ADR 0002 and 0005 remain
valid history.

## Contents

1. Context: what exists
2. Owner decisions
3. Findings in the existing code
4. Architecture and dependency direction
5. The SDK crate
6. Plugin contract
7. API compatibility and crate identity
8. Composition and registration
9. Installation, build, and update workflow
10. Plugin, host, account, and storage identity
11. Schema change: migration 0008
12. Account backends at runtime
13. Provider credential lifecycle
14. Missing, disabled, and unavailable backends; startup recovery
15. Administration (M4)
16. Security and trust
17. Backup, restore, and deployment recovery
18. Slices: what M4-0a/b must resolve and what waits
19. Acceptance criteria
20. Alternatives, consequences, and open decisions

## 1. Context: what exists

As of M3-4 (`e5ce75f`):
- `src/hosts/backend.rs` defines the dyn-compatible `Backend` trait with
  boxed futures:
  - operations: capabilities, check, quota, put, ranged get, head, paged
    list, and delete;
  - `AsyncRead`/`AsyncWrite` bodies through 64 KiB buffers;
  - immutable objects, exact lengths, and normalized `BackendError`
    outcomes, including `UnknownOutcome`;
  - cancellation by dropping the future.
- `src/hosts/registry.rs` and migration 0002 hold the hosts and accounts:
  - `accounts` has `backend` limited to `'localdisk'`, the `localdisk_*`
    columns, and AUTOINCREMENT ids;
  - triggers forbid hard deletes, changing an account's host, backend, or
    root, and leaving `removed`.
- Five tables reference `accounts (id)` by foreign key:
  - `account_capacity` and `capacity_reservations` (0003);
  - `shard_objects` (0004);
  - `backup_accounts` and `checkpoint_copies` (0005).

  One trigger on another table queries `accounts`: `shard_objects_insert_rules`
  (0004, "a shard account must belong to its host").
- `src/metadata.rs` runs the compile-time `MIGRATOR` on the single writer
  connection (`foreign_keys(true)`, WAL, `synchronous = FULL`) before any
  reader is opened. On a migration error it closes the writer.
- `src/storage/pool/mod.rs` `BackendSet` is a `HashMap<AccountId,
  Arc<dyn Backend>>`.
  - It is built once at startup (`BackendSet::open_localdisk`) and moved
    into `Pool`; the library's `Backups` takes its own copy.
  - A missing entry means unavailable:
    - placement receives an `unavailable` set (`write.rs`);
    - reads count it as a failed index and persist nothing (`read.rs`);
    - abandoned-object cleanup leaves the objects `remaining`
      (`delete_objects`);
    - backups report the destination as failed (`backup/mod.rs`).
- `src/main.rs` (829 lines) parses the CLI and wires everything.
- `backup::restore` takes `&[Arc<dyn Backend>]`; the CLI opens only local
  directories.
- `tests/backend.rs` runs one `contract` function against localdisk and the
  fault wrapper.

## 2. Owner decisions

The owner decided on 2026-12-09, and confirmed on 2026-12-10 after the
review:
- **Build-time Rust plugins, installed and built explicitly with Cargo.**
  No dynamic libraries, native ABI loading, WebAssembly, IPC plugin
  processes, repository catalogs, or automatic discovery without a future
  architecture change.
- **Individual plugin selection from multiple independent sources.** No
  single official hoster repository.
- **A dedicated SDK crate** (confirmed 2026-12-10).
- **Decisions D1-D6** of section 20 (2026-12-10).
- **Real hosters live outside the core repository.** A new compatible
  hoster needs no core source change.
- **No in-server fetching or building.** The server never downloads,
  compiles, installs, or updates plugins and needs no Rust compiler.
  Runtime configuration may only enable or disable compiled plugins.
- **M1-M7 stay free of live provider traffic,** real provider SDKs, and
  real provider credentials. Synthetic plugin fixtures are allowed.

## 3. Findings in the existing code

**First revision (from reading the code):**
- **F1: the contract is a sound base.** `Backend` is dyn-compatible and
  separates provider behavior from storage policy. The data plane needs
  no redesign.
- **F2: external crates cannot implement `list`.** `ListCursor` is
  `pub struct ListCursor(pub(crate) String)`, and `check_range` and
  `check_list_limit` are crate-private.
- **F3: the contract types cannot evolve compatibly.** `BackendError`,
  `Capabilities`, and `Quota` are exhaustive.
- **F4: the registry is closed.**
  - The `CHECK (backend IN ('localdisk'))` constraint and the `localdisk_*`
    columns forbid any other backend.
  - An unknown backend string becomes `RegistryError::Corrupt`, and
    `Registry::accounts` collects with `?`. One such row would make every
    account listing fail, and `serve` with it.
- **F5: one bad account stops the daemon.** `BackendSet::open_localdisk`
  propagates the first open error, so one missing localdisk root aborts
  `serve`. The unavailable path itself is safe but records no reason.
- **F6: the CLI is not reusable.** All wiring is in `src/main.rs`.
- **F7: the contract test is localdisk-specific.** It asserts exact quota
  accounting and immediate listing visibility, which are localdisk
  properties, not the contract.
- **F8: core TLS is safe from plugin features.** `src/http/tls.rs` pins
  the aws-lc-rs provider explicitly, so plugin feature unification cannot
  switch the server's TLS provider.
- **F9: some documents are out of date** (corrected; see
  `docs/verification.md`).

**Added in revision 2 (independent review, checked against the code):**
- **F10: SQLite cannot rebuild `accounts` inside a normal migration.**
  The five referencing tables and the cross-table trigger above block the
  naive procedure. The project's own stack reproduced every failure the
  review reported (section 11).
- **F11: the backend set is static.** It is filled once at startup and
  copied by value. An account created, reconfigured, or reauthenticated
  later is not seen by an existing `Pool` or `Backups` (section 12).
- **F12: put reconciliation uses the wrong capability.** `put_shard`
  (`write.rs`) treats `head` → `NotFound` as proof that an ambiguous put
  published nothing, but only `if capabilities().consistent_listing`.
  Listing consistency and "an ambiguous put that `head` cannot find will
  never appear" are different guarantees (section 6.2).
- **F13: one localdisk put error comes after publication.**
  `LocalDisk::put_inner` hard-links (publishes) the object, then fsyncs
  the directory. If that fsync fails, `put` returns `Io` for an object
  that exists. `put_shard` maps every error except `UnknownOutcome` and
  `AlreadyExists` to `Absent`. So the row would claim "known not to
  exist", and cleanup of an abandoned version would never delete the
  object.

  The effect is a storage leak, not data loss: no commit counts the shard.
  It violates the rule in section 6.2 and is fixed in M4-0a.
- **F14: no deadline is enforced on backend operations.** There is no
  timeout around backend calls in `src/storage` or `src/backup`. The
  documented contract says callers apply deadlines by dropping futures,
  but no caller does. Localdisk hardly needs one; a network plugin does
  (section 6.2).

## 4. Architecture and dependency direction

```text
            cloude_pool_backend  (SDK: contract + plugin descriptor + contract suite)
              ^            ^                        ^
              |            |                        |
   cloude_pool (core)   hoster-a (repo A)     hoster-b (repo B)     <- plugins know only the SDK
   lib + default bin       ^                        ^
   (localdisk built in)    |                        |
              ^            |                        |
              +------ deployment crate (operator) --+
                      main.rs: cloude_pool::cli::run(plugins)
```

- **Core repository (`cloude_pool`):**
  - all provider-independent services;
  - the plugin registry (`PluginSet`);
  - the built-in localdisk plugin and the fault wrapper;
  - the generic probe (M8).

  Its own binary is the deployment with no external plugins. It builds
  and tests without any external plugin.
- **SDK (`cloude_pool_backend`, name proposed).** A workspace member that
  depends only on `tokio` (io-util) and `thiserror`, both already in the
  lockfile.
- **External hoster repositories.** One or more plugin crates, each
  depending on the SDK and its own provider client, never on the core or
  on other plugins.
- **Deployment project.** The operator's binary crate. It depends on the
  core and the selected plugins and registers them.

There are no cycles and no provider names, provider Cargo features, or
provider lists in the core.

## 5. The SDK crate

**Why extract it.** Extraction is not for appearance:
- **Dependency weight.** A plugin that depended on `cloude_pool` would
  compile sqlx, SQLite, aws-lc-sys, axum, and rustls to implement nine
  methods, and would need the core repository for its own CI.
- **The compatibility statement.** The SDK's semver version is the
  backend API compatibility statement; the core's version changes for
  unrelated reasons.
- **A narrow surface.** Plugins get a dependency boundary from namespace,
  keys, metadata, placement, and other plugins. It is not a security
  boundary (section 16).

**Contents (moved, not redesigned):**
- from `backend.rs`: the `Backend` trait, `BackendError`, `Body`, `Sink`,
  `BoxFuture`, `Capabilities`, `Limit`, `Usage`, `Quota`, `ObjectName`,
  `StoredObject`, `ListCursor`, `ListPage`, and the two limit constants;
- the stream buffer constant;
- the plugin descriptor and factory (section 6.3);
- the contract suite behind a `contract` feature (section 6.5).

The core re-exports it all from `cloude_pool::hosts`, so existing paths
keep working.

**Required API changes:**
- `ListCursor::new`/`as_str` and public range/list helpers (F2);
- `#[non_exhaustive]` on growing types, with constructors (F3). The core's
  `BackendError` matches gain a wildcard arm. An unrecognized error is not
  retryable, and for a put it is an unknown outcome;
- the capability changes of section 6.2.

**Workspace.** The root `Cargo.toml` keeps the `cloude_pool` package and
adds `[workspace] members = ["backend"]`; there is one `Cargo.lock`. The
checks gain `--workspace`.

## 6. Plugin contract

### 6.1 Data plane: unchanged

The data plane stays as ADR 0005 section 2 defines it:
- bounded streaming within the SDK buffer constant;
- exact-length puts and ranged gets;
- immutable objects;
- typed normalized errors with `is_retryable`;
- paged listings that are evidence, not inventory;
- a dropped put is an unknown outcome reconciled by `head`;
- `Limit::Unknown` is never unlimited.

Retry policy stays in the core. Further rules for plugins:
- **No blocking** on async workers, and no detached tasks outliving an
  operation.
- **Secrets stay out of errors:** no secrets, response bodies, or signed
  URLs in errors or `Debug` output.
- **`open` sends no provider traffic.**
- **Panics are bugs.** A panic in a put future is an unknown outcome,
  like a drop.

### 6.2 Outcome and consistency semantics

These are separate guarantees. Today's code merges two of them (F12).
For each, what it says and whether every plugin must provide it:

| Guarantee | Meaning | Required of every plugin? |
|---|---|---|
| **G1 Authoritative absence** | `NotFound` from `head`, `get`, or `delete` states that the account is reachable, authenticated, and correctly scoped, and the object is absent now. Missing containers, permissions, expired auth, and transport errors are never `NotFound`. | Yes. The pool's cleanup records `NotFound` on delete as removed. |
| **G2 Error finality for puts** | A `put` error other than `UnknownOutcome` means nothing was published and nothing will be. Anything that may have published is `UnknownOutcome`. A dropped future carries no guarantee. | Yes. `put_shard` records other errors as `Absent`. Localdisk violates this in one place (F13), fixed in M4-0a. |
| **G3 Read-after-write** | After `put` returns `Ok`, `head` and `get` find the object. | Capability `read_after_write`. Without it, verification reads may fail temporarily and are retried, never taken as loss. |
| **G4 Settled absence after an ambiguous put** | After a put returned `UnknownOutcome` (not after a dropped future), a following `NotFound` from `head` proves that this attempt published nothing and never will. There is no delayed publication. | Capability `settled_put_absence`. `put_shard` retries only with it. Without it the shard stays `planned` (unknown) for later reconciliation. |
| **G5 Listing consistency** | A listing reflects every completed put and delete at once. | Capability `consistent_listing`, the existing meaning. Evidence only: after M4-0a no correctness decision depends on it. |
| **G6 Confirmed deletion** | After `delete` returns `Ok` or `NotFound`, `head` returns `NotFound`. | Yes (consistent with G1). Provider trash, versioning, and delayed quota release are plugin concerns, characterized at M8; quota stays an observation. |

**Localdisk** claims G3, G4, and G5. The fault wrapper passes its inner
backend's claims through. Its "lost reply" fault stores the object and
then returns `UnknownOutcome`, which `head` finds; that still satisfies
G4. Existing localdisk behavior and the pool tests are therefore
unchanged. Making `put_shard` depend on G4 is stricter than today for
backends that claim only G5; it never weakens the contract.

**Cancellation versus deadlines:**
- *Documented now:* dropping an operation's future cancels it. For a put,
  the outcome is unknown.
- *Not done today (F14):* no caller enforces a deadline.
- *To be added in M6:* the core enforces an outer deadline on every
  backend operation. It is configurable per account, with a plugin-supplied
  default in `PluginInfo`. An expired deadline is a cancellation: for a
  put, an unknown outcome; for other operations, `Unavailable` for health
  accounting. Plugins should also use their own connect and read timeouts.
- *Required before any real plugin (M8).*

### 6.3 Static plugin metadata and factory

Illustrative shape, not final API:

```rust
pub struct PluginInfo {          // #[non_exhaustive], 'static
    pub id: &'static str,        // stable namespaced identity (section 10)
    pub version: &'static str,   // env!("CARGO_PKG_VERSION"), informational
    pub name: &'static str,
    pub description: &'static str,
    pub failure_domain_hint: &'static str,
    pub fields: &'static [Field],  // configuration descriptor (6.4)
    pub layout: u32,             // layout given to new accounts (section 10)
}

pub trait BackendPlugin: Send + Sync + 'static {
    fn info(&self) -> &'static PluginInfo;
    /// Checks and canonicalizes a configuration; returns the canonical
    /// storage identity (section 10). No network.
    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>>;
    /// Opens one account from its stored identity, layout, and settings,
    /// without the metadata database. No provider traffic.
    fn open<'a>(&'a self, req: OpenRequest<'a>)
        -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>>;
}
```

- **Static versus dynamic.** `PluginInfo` is static. Account-specific facts
  are dynamic: `Backend::capabilities` (including the G3-G5 flags, which
  may differ per account), `quota`, and `check`. Health observations are
  the core's M6 records.
- **Identity checks.** The `OpenRequest` carries the stored storage
  identity and, once confirmed, the provider account identity (section
  10). A plugin must refuse operations that would reach a different
  provider account. It returns a new non-retryable outcome,
  `IdentityMismatch`; the core shows the account as unavailable for that
  reason. This is added with the credential handle (section 13), because
  only credentials can redirect an account.
- **Not standardized now:**
  - interactive auth flows (M8);
  - provider-assigned opaque object ids;
  - server-side copy;
  - resumable uploads;
  - retry hints beyond `RateLimited { retry_after }`.

### 6.4 Configuration descriptor

`Field { key, label, help, kind, required, role }`:
- `kind`: text, integer range, bool, choice, or local path;
  non-exhaustive.
- `role`:
  - `Location` fields determine the storage identity and are immutable;
  - `Setting` fields are mutable.

A `Secret` kind arrives with section 13 (M6). The M4 UI renders forms from
the descriptor and shows the per-field errors from `validate`.

Localdisk becomes the built-in plugin `localdisk`:
- `root`: a `Location` path;
- `quota_bytes`, `max_objects`, and `max_object_bytes`: `Setting`
  integers.

Its validation and root-overlap checks stay exactly as today (section 10).

### 6.5 Reusable contract suite

The SDK `contract` feature runs on an empty dedicated account (`&dyn
Backend`) and checks:
- exact round trips;
- ranges and range errors;
- G1 for absent objects;
- immutability;
- that short and long bodies publish nothing (G2);
- bounded buffers;
- pagination and limits;
- that a cancelled put publishes no partial object;
- G6.

The G3-G5 checks run only where the backend claims them. Exact quota
accounting stays localdisk-only (F7). The core's `tests/backend.rs` calls
the suite for localdisk and the fault wrapper, so existing coverage is
kept. Plugins use it as a dev-dependency feature; with resolver 2 that
does not leak into deployment builds. Real-provider runs are M8 probes
with owned-run manifests.

## 7. API compatibility and crate identity

One compilation means one SDK copy:
- A plugin needing a semver-incompatible SDK fails resolution.
- Two copies of the SDK (different sources or majors) make distinct trait
  types, so the build fails.
- A nominally identical fork from another source is a distinct package and
  fails the same way.

A runtime API-version check would compare a constant with itself, so none
is added.

Checked on 2026-12-09 with throwaway crates (system cargo 1.92.0, not the
pinned 1.100.1; offline or with crates.io replaced by an empty directory):

| Case | Result |
|---|---|
| Plugin requires `^0.2`, deployment provides 0.1.3 | `failed to select a version for the requirement zz_pool_sdk = "^0.2"` naming the plugin |
| Plugin and core get different SDK copies | `E0277 ... not satisfied` with `note: there are multiple different versions of crate zz_pool_sdk in the dependency graph` |
| Unpublished SDK name supplied by `[patch.crates-io]` | Builds; one SDK copy |
| Core from `git rev = X` and SDK patched from the same rev | One SDK copy, source `git+file://...?rev=X` |
| Plugin dependency not registered, with `#![deny(unused_crate_dependencies)]` | `extern crate zz_plug is unused`: build fails |

Cargo cannot catch a semantic break shipped under a compatible version.
Mitigations: SDK semver discipline, the versioned contract suite, and
optionally `cargo-semver-checks` (a new tool, owner approval).

## 8. Composition and registration

```rust
#![forbid(unsafe_code)]
#![deny(unused_crate_dependencies)]

fn main() -> std::process::ExitCode {
    let mut plugins = cloude_pool::plugins::PluginSet::builtin(); // localdisk
    plugins.add(&hoster_a::PLUGIN);
    plugins.add(&hoster_b::PLUGIN);
    cloude_pool::cli::run(plugins)
}
```

- The core's `src/main.rs` becomes
  `cloude_pool::cli::run(PluginSet::builtin())`. The CLI moves into the
  library unchanged (F6).
- `PluginSet` validates id grammar and rejects duplicates, including a
  collision with a built-in, before any state is opened.
- No core code matches on plugin ids; ids are data.
- **Runtime activation (D4).** `serve --plugins ID[,ID...]` is an optional
  allowlist; without it, every compiled plugin is enabled. Listing an id
  that is not compiled is a startup configuration error naming the
  compiled ids. A compiled plugin left out is "disabled" (section 14).
- `cloude_pool plugins` lists the compiled plugins: id, version, crate,
  and SDK version. With `--state-dir` it also lists the ids that accounts
  reference and whether each is compiled and enabled. It takes the state
  lock, so it runs while the daemon is stopped.

**As implemented (M4-0b-3, 2026-12-17).**
- `--plugins` with an id that is not compiled ends with exit status 2
  before any state is touched. `localdisk` can be left out like any other.
- `cloude_pool plugins` prints id, version, layout, status, name, and
  fields. It does not print the crate or the SDK version: nothing records
  the crate, and one build has one SDK.
- With `--state-dir` it counts the accounts per plugin id. It accepts
  `--plugins` too, since the allowlist belongs to a `serve` run and is not
  stored. It opens no account.

## 9. Installation, build, and update workflow

The deployment project is a Cargo project under the operator's version
control: `Cargo.toml`, `Cargo.lock`, `src/main.rs`, `rust-toolchain.toml`,
and `deny.toml`.

| Task | How |
|---|---|
| Add a plugin | `cargo add --git <url> --rev <commit> <package>` (or `--path`), plus one `plugins.add(...)` line; the lint enforces the line |
| Remove a plugin | `cargo remove <package>` and delete its line |
| Update a plugin | Change `rev`, run `cargo update -p <package>`, review the source and `Cargo.lock` diffs |
| List plugins | `cargo tree --depth 1`; `cloude_pool plugins` on the built binary |
| Check compatibility | `cargo build --locked`, `cargo test` in the deployment, `cargo deny --locked check`; each plugin runs the SDK suite in its own repository |
| Build | `cargo build --release --locked`; the executable needs no Rust |
| Reproduce | Check out the deployment commit, `cargo build --locked` with the pinned toolchain, and archive `cargo vendor` output |

Rules:
- Pin git sources by `rev`.
- Supply the SDK through `[patch.crates-io]` from the same core source and
  revision (D2, through M7). Plugins declare it as a version
  requirement and patch it the same way in their own repositories.
- The deployment `deny.toml` keeps `unknown-git = "deny"` with an explicit
  `allow-git` list.
- An optional `[package.metadata.cloude_pool]` records each plugin's
  expected id, which a deployment test compares with `PluginInfo::id`.

A dedicated deploy tool was deferred to M7. The composition test
(`tests/composition.rs`) showed no friction that needs one:
- Two copies of the SDK are refused by Cargo or the compiler, whatever their source.
- `cargo deny` cannot allow a `file://` repository, which has no host. A plugin
  from a local repository needs `--path`, or an address that git maps to it.
- Cargo fetches no git repository with `--offline`, not even a local one.

`serve` never fetches, builds, or updates anything.

## 10. Plugin, host, account, and storage identity

**Plugin id.** Declared by the plugin and stored in `accounts.backend`.
- Grammar: lowercase labels `[a-z0-9]+(-[a-z0-9]+)*` joined by `.`, at
  most 64 characters.
- External ids need two or more labels. Single-label ids are reserved for
  built-ins, so the stored `localdisk` stays valid.
- Never derived from the repository URL, crate name, build order, or
  display name. Permanent: a rename is a new plugin.
- Collisions are rejected per build; there is no global registry.

**Host.** A configured storage or mirror group, unchanged and not tied to
a plugin. The failure domain defaults to the plugin's hint and the owner
can edit it. Hosts using the same plugin or provider are not independent
by default.

**Account.** One backend identity. Host, plugin id, storage identity, and
layout are immutable. Lifecycle is unchanged (ADR 0005).

**Layout.** A plugin-defined integer stored per account at creation. It
fixes how object names map to provider objects. A plugin opens every
layout it ever issued. An unsupported layout makes the account unavailable
(`LayoutUnsupported`), never empty.

**Storage identity.** Labels and credentials identify nothing. There are
two parts:
- *Storage identity:* the canonical location the plugin's `validate`
  derives from the `Location` fields, for example provider endpoint,
  container, and prefix. Known at creation, without network, and
  immutable.
- *Provider account identity:* the provider's stable principal, its
  quota and suspension domain, as the provider reports it after
  authentication.
  - It is unknown (NULL) until the owner's explicit first check. It is
    then recorded once and is immutable.
  - An account whose provider identity the plugin requires but has not yet
    confirmed is **not eligible for placement**. Reads and cleanup are not
    affected; it has no data yet.
  - Localdisk needs no provider identity; its storage identity is the
    canonical root.

**Independence rules:**
- **No duplicate storage.** `UNIQUE (plugin_id, storage_identity)`, plus
  the plugin's `conflicts` hook for overlap (localdisk: nesting).
- **One pool account per provider account, pool-wide.** `UNIQUE
  (plugin_id, provider_account)` (SQLite allows several NULLs). Two
  prefixes in one provider account share quota, suspension, and outage.
  Counting them as distinct accounts would co-locate stripe indexes. They
  are refused, not treated as independent (decision D6, accepted).
- **Credential replacement cannot redirect an account.** A new credential
  must authenticate as the recorded provider account. Otherwise the
  plugin reports `IdentityMismatch` and the core refuses to store the
  credential (section 13).
- **Localdisk keeps every existing protection.** Roots are absolute,
  canonical, UTF-8, existing, and non-overlapping with each other and with
  the state directory. They stay in the `localdisk_*` columns and in the
  registry's code. Localdisk accounts on one physical disk share failure
  and capacity; that is acceptable for a simulation and stays documented.

**What cannot be verified** (documented, shown in the UI where known):
- the same provider account reached through two different plugins (ids
  are compared only within one plugin);
- separate provider accounts that share a quota or billing domain (family
  plans, organizations), unless the provider exposes it;
- correlated failures across hosts on one provider, region, or payment
  method. The host failure domain records this risk, and protection
  reports (M5/M6) should warn when complete mirrors share a failure
  domain.

**As implemented (M4-0b-3, 2026-12-17).**
- **SDK:** `PluginInfo::provider_account` says that a plugin needs the
  confirmation. `Backend::provider_account` reports the identity, by
  default `None`. The contract suite checks that it is stable and not
  empty.
- **`Registry::confirm_provider_account(id, backend)`** asks the opened
  backend and records the answer once. It is refused when the provider
  reports none, when another account of the plugin has the same one, and
  when it differs from the confirmed one. An unreachable provider changes
  nothing. Asking again with the same answer succeeds.
- **No data before confirmation:** placement and backups skip the account.
  It is still opened, read, and cleaned. The check reads the database in
  the transaction that plans the write, so a confirmation counts at once,
  without a restart. `serve` names the accounts that wait for it.
- The caller passes the backend that is already open: a second instance of
  a localdisk account would clear the staging files of the first.
- Nothing calls it yet outside tests. The "check account" action is M4-3
  (section 15).

## 11. Schema change: migration 0008

### Why a change is needed

The CHECK on `accounts.backend` forbids every non-localdisk account. SQLite
cannot alter a CHECK constraint (F4), so the only change made to
`accounts` is to relax that CHECK. Its columns stay identical. Plugin data
goes into separate tables, as the review suggested:

- **`account_storage`** (0008): `account_id` (primary key, references
  `accounts`), `plugin_id`, `storage_identity`, `layout`, and
  `provider_account` (NULL until confirmed).
  - Constraints: `UNIQUE (plugin_id, storage_identity)` and
    `UNIQUE (plugin_id, provider_account)`.
  - Triggers:
    - the row is immutable, except `provider_account`, which can change
      once from NULL;
    - no deletes;
    - `plugin_id` must equal `accounts.backend`, and is never
      `localdisk`.
  - Every non-localdisk account has one row, written in the same
    transaction. An account without one is unavailable
    (`ConfigurationMissing`), never `Corrupt` for the whole registry.
- **`account_settings`** (0008): `account_id` (primary key), the canonical
  text of the `Setting` fields, and an update time. It is mutable.
  Localdisk keeps its `localdisk_*` columns.
- **`account_secrets`**: not in 0008. It comes with section 13 in M6,
  per decision D3.

### Procedure

Tested on the project's own stack (section "Evidence" below):
1. The first line is `-- no-transaction`. In SQLx 0.9.1 that is the only
   way to run `PRAGMA foreign_keys = OFF` outside a transaction; inside
   one it is silently ignored.
2. `PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE;`
3. Save the AUTOINCREMENT high-water mark:
   `CREATE TEMP TABLE m8_seq AS SELECT seq FROM sqlite_sequence WHERE name = 'accounts'`.
4. `DROP TRIGGER IF EXISTS shard_objects_insert_rules`. It is the only
   trigger elsewhere that queries `accounts`. Without dropping it, the
   rename fails with "error in trigger shard_objects_insert_rules: no
   such table: main.accounts".
5. `DROP TABLE IF EXISTS accounts_new`. Create `accounts_new` with the
   identical columns and the relaxed CHECK. Then run `INSERT INTO
   accounts_new SELECT * FROM accounts`, `DROP TABLE accounts`, and
   `ALTER TABLE accounts_new RENAME TO accounts`.
6. Restore the high-water mark: `UPDATE sqlite_sequence SET seq = (SELECT
   seq FROM temp.m8_seq) WHERE name = 'accounts'`.
7. Recreate verbatim the index `accounts_host`, the three `accounts`
   triggers, and `shard_objects_insert_rules`.
8. Create the new tables with `IF NOT EXISTS`.
9. A guard that aborts on any foreign-key violation:
   `CREATE TEMP TABLE m8_guard (violations INTEGER NOT NULL CHECK
   (violations = 0)); INSERT INTO m8_guard SELECT count(*) FROM
   pragma_foreign_key_check;`. Then drop the temp tables.
10. `COMMIT; PRAGMA foreign_keys = ON;`

### Required properties

- **Safe to run twice.** SQLx 0.9.1 runs a no-transaction script and only
  afterwards inserts its `_sqlx_migrations` row, outside the script's
  transaction. A crash between the two runs 0008 again at the next start,
  so the script must be a pure rebuild into the target state. It is
  (tested).
- **Atomic on failure.** A failing statement stops the script with its
  transaction open. `MetadataStore::open` closes the writer on a migration
  error, which rolls the transaction back, and the foreign-key setting dies
  with the connection. A test must keep that behavior.
- **The plugin-id CHECK in SQL is coarse.** It allows `localdisk` or a
  3-64 character dotted lowercase id. The exact grammar is enforced in
  Rust.
- **Rejected alternatives:**
  - `PRAGMA legacy_alter_table = ON` instead of step 4 works, but in the
    test it lowered the AUTOINCREMENT high-water mark from 13 to 8, which
    would let ids be reused.
  - `PRAGMA writable_schema` editing of the CHECK text is documented by
    SQLite for removing CHECK constraints. It is rejected because a
    mistake corrupts the database, and the required `PRAGMA
    schema_version = N` needs a literal that a static migration cannot
    compute.
  - Deferring foreign keys inside a normal transaction
    (`PRAGMA defer_foreign_keys`) fails at COMMIT with "FOREIGN KEY
    constraint failed": dropping the parent table counts violations that
    the later rename does not clear. Checked only with Python's SQLite
    3.45.1 on a two-table model, not with the bundled 3.54.1.

### Evidence (2026-12-10)

The test used the project's locked SQLx 0.9.1 and bundled **SQLite
3.54.1**; the review used 3.46.1.
- **Setup.** A temporary integration test built a database through the
  real library and migrations 0001-0007:
  - 8 localdisk accounts on hosts of 5 and 3 accounts, with capacity
    observations;
  - one committed 1.5 MB file (5 shard rows) and one staged file (3 shard
    rows, 3 reservations);
  - one backup account and one checkpoint copy;
  - an AUTOINCREMENT gap (high-water mark 13, maximum id 8).
- **Runs.** It ran candidate 0008 scripts through SQLx's runtime
  `Migrator` with the `metadata.rs` writer options. The candidates and the
  probe were scratch files; the probe was deleted afterwards.

| Candidate | Result |
|---|---|
| Normal (transactional) migration with `PRAGMA foreign_keys = OFF` | `FOREIGN KEY constraint failed` at the drop; nothing changed; version 8 not recorded |
| No-transaction, foreign keys off, trigger not dropped | `error in trigger shard_objects_insert_rules: no such table: main.accounts`; nothing changed |
| No-transaction with `legacy_alter_table` | Succeeded, but `seq` went 13 → 8 |
| Procedure above with a failing statement injected after the drop | Failed; schema and rows unchanged after the writer closed; version 8 not recorded |
| Procedure above on a database with an orphan `backup_accounts` row | The guard failed (`CHECK constraint failed: violations = 0`); everything rolled back |
| **Procedure above** | Succeeded: see below |

What the successful run kept and enforced:
- **Data:** account rows identical; child row counts identical (8, 3, 8,
  1, 1); `seq` stayed 13; `foreign_key_check` empty; `integrity_check`
  `ok`; foreign keys on again.
- **Schema:** every index and trigger text identical; only the `accounts`
  table text changed, and `account_storage` was added.
- **Re-run:** running the script again on the migrated database succeeded
  and changed nothing.
- **Enforcement afterwards:**
  - a shard row on another host's account: refused by the host rule;
  - hard delete of an account and changing a root: refused;
  - an account with a missing host: refused (foreign key);
  - `Bad Id`, a single-label id, and a plugin account with a localdisk
    root: refused (CHECK);
  - a new plugin account received id 14, after the preserved high-water
    mark.

### As implemented (M4-0b-1, 2026-12-17)

`migrations/0008_plugin_accounts.sql` follows the procedure above, with two
corrections found while planning it and one addition:
- **Step 4 drops two triggers, not one.** The new trigger that compares
  `account_storage.plugin_id` with `accounts.backend` also queries
  `accounts`. On a re-run it exists, and the rename would fail with
  "error in trigger account_storage_matches_account: no such table:
  main.accounts". The experiment had no such trigger.
- **Step 6 uses `COALESCE(..., 0)`.** A database without any account has no
  mark to restore, and the plain update would store NULL.
- **`account_settings` references `account_storage`**, not `accounts`, so a
  localdisk account cannot have a settings row.

The tests fill a database through the library and then take it back to
version 7 (`tests/common/schema.rs`), instead of a stored fixture, whose
absolute localdisk roots would not match the test machine.

### Tests required for M4-0b

Done in M4-0b-1, on Linux and in CI on Linux and Windows. These
needed the real migration compiled into `MIGRATOR`:
- the migration through `MetadataStore::open`, the binary, and both CI
  platforms;
- a populated-database test kept in `tests/`;
- **restore from a pre-0008 checkpoint.** `restore` installs the snapshot
  and opens the store, which migrates it. The test must cover a checkpoint
  taken before 0008, restored by a 0008 binary, and then served.
- a crash between the script and the bookkeeping, through the binary.

A database migrated to 0008 cannot be opened by an older binary; migrations
only move forward, as before.

## 12. Account backends at runtime

The plugin set is fixed when the binary is built, and the enabled set when
it starts. That is not the same as dynamic **account instances**, which
are about which `Arc<dyn Backend>` serves an account while the daemon
runs.

**Early M4 (M4-0b, M4): restart-based activation.** Decision D5,
accepted as temporary until M6.
- `BackendSet` stays immutable for a run. It is built at startup from the
  registry and the enabled plugins, now one account at a time, with
  reasons (section 14).
- **What applies at once, without touching the set:** lifecycle toggles.
  Placement reads `lifecycle` from the database at each write
  (`storage/placement/ledger.rs`), so disabling an account stops new
  placement immediately. A disabled account stays opened, readable, and
  cleanable, exactly as today; this is the existing policy and stays.
  `BackendSet` keeps opening every account that is not `removed`.
- **What applies at the next start:** a new account, changed settings, and
  a changed runtime allowlist. The UI shows "takes effect after restart".
  This matches today: `add-local-account` needs the daemon stopped.

**Implemented in M6-2: ADR 0014 section 3.**

**M6: a shared account-backend registry**, when reauthentication and
reconnection need it:
- One registry shared by `Pool`, `Backups`, health, and admin. Each slot
  is `Opened(Arc<dyn Backend>, generation)` or
  `Unavailable(reason, generation)`.
- It sits behind a small `std::sync::RwLock` map that is never held across
  an await; this is not shared mutable service state.
- **In-flight operations:**
  - an operation takes a snapshot of its slot's `Arc` when it starts and
    keeps it to the end;
  - replacing or disabling a slot never cancels or redirects in-flight
    work; it only affects operations that start later;
  - in-flight work ends with its own outcomes, and an ambiguous put is
    reconciled as usual;
  - an old instance is freed when its last operation ends. Dropping it
    is neither a commit nor a rollback.
- **Reasons only change state through explicit steps.** A slot moves to
  unavailable on health evidence or owner action and back after a
  successful check. Pending cleanup and reconciliation then resume.

Until M6 nothing replaces a backend while the daemon runs, so none of this
is needed earlier.

## 13. Provider credential lifecycle

**Implemented in M6-3: ADR 0014 section 4.**

Designed now, implemented in M6 with synthetic plugins, and given real
flows only in M8. Secrets live encrypted in the metadata database
(decision D3, option (a)).
- **Boundary.** The core owns storage of secrets; the plugin owns the
  provider protocol. In `OpenRequest`, a plugin receives an
  account-scoped credential handle:
  - `current()` returns the secret and its generation;
  - `replace(new, expected_generation)` stores a new secret atomically if
    the generation still matches (compare-and-swap in one short core
    transaction).

  The plugin never receives a database handle, the data key, the derived
  secret key, or another account's handle. This is a dependency boundary
  in one process, not isolation (section 16).
- **Storage** (D3 (a)): `account_secrets (account_id, key_id,
  generation, nonce, ciphertext, updated_at)`, encrypted with AES-256-GCM
  under an HKDF key derived from the data key with its own domain
  ("cloude_pool provider secret v1"). The account id and generation are
  bound as AAD. The SDK `Secret` type zeroizes and has a redacted `Debug`.
- **Rotating refresh tokens.** The plugin refreshes single-flight per
  account instance (one instance per account per process; one daemon per
  state directory). It calls `replace` with the new token before using it
  for anything else.
  - If storing fails (database busy, disk full), the plugin may keep
    serving with the in-memory token. The core marks the account
    "credential not durable" and alerts.
  - A crash between the provider's rotation and a successful `replace`
    leaves only an invalidated token on disk. After the restart the
    account reports `AuthExpired`, and the owner reauthenticates.

  This window cannot be closed for providers that invalidate the old token
  at rotation. Its worst outcome is a reauthentication, never data loss
  and never repair.
- **Concurrency.**
  - `replace` with a stale generation fails, and the plugin rereads.
  - Owner reauthentication (admin) and the plugin's own refresh both go
    through `replace`; the owner's write wins by bumping the generation.
  - The CLI cannot race the daemon: both take the state lock.
- **Reauthentication cannot redirect an account.** A new credential is
  first checked against the recorded provider account (section 10). On a
  mismatch it is discarded, not stored.
- **Clean-machine restore.**
  - Checkpoints carry the latest stored secrets (D3 (a)).
    Non-rotating credentials keep working. Rotated tokens may already be
    invalid, so those accounts report `AuthExpired` until the owner
    reauthenticates.
  - Either way, credentials needed to reach a backup destination come
    from the operator at restore time, never only from inside the backup.

## 14. Missing, disabled, and unavailable backends; startup recovery

`BackendSet` keeps "no opened backend means unavailable" and gains a reason
per account. Opening is per account; one failure never aborts startup
(F5).

| Condition | Detected | Opened | Reads | New placement | State changed by the condition |
|---|---|---|---|---|---|
| Selected plugin fails to compile | Deployment build | (no new binary) | Old binary keeps running | - | None |
| Plugin not in this binary | Startup | No: `PluginMissing` | Other copies | Excluded | None |
| Compiled plugin disabled at runtime | Startup | No: `PluginDisabled` | Other copies | Excluded | None |
| `--plugins` names a plugin that is not compiled | Startup | - | - | - | Startup error; nothing opened |
| Open fails, configuration missing, layout unsupported | Startup | No: reason | Other copies | Excluded | None |
| Identity mismatch (M6+) | Check or operation | Instance refuses | Other copies | Excluded | M6 observation |
| Account disabled (lifecycle) | Registry | Yes, as today | Allowed, as today | Excluded | Owner action only |
| Provider temporarily unavailable or rate limited | Outcome | Yes | Fall back | Excluded while unhealthy (M6) | M6 health observation |
| Expired or invalid provider auth | `AuthExpired`/`Blocked` | Yes | Fall back | Excluded (M6) | M6 auth state |
| Positively missing object (G1) | `NotFound` | Yes | Other indexes | - | Copy-level absence, then repair (M6) |
| Permanent account loss | Explicit owner declaration only | - | Ineligible | Ineligible | `declared_lost` (M6) |

**What a missing or disabled plugin must not do.** By itself, it never:
- changes the account, `account_storage`, settings, lifecycle, or capacity
  observation (stale, but kept);
- changes mirror targets or backup settings;
- marks a copy absent or creates `NotFound`;
- classifies anything as lost, or starts repair, retirement, or deletion.

**What recovery still does.** The rule above does not mean every row stays
literally unchanged during a start. Legitimate recovery that does not
depend on the missing plugin runs as before:
- `Pool::open` abandons every staged version left by the previous run.
  That covers its namespace state, `settle_abandoned`, and the release of
  its capacity reservations.
- Abandoned-version objects on available accounts are deleted and their
  rows become `absent`. Those on unavailable accounts stay
  `planned`/`stored` as pending cleanup (`remaining`), retried at later
  starts and cleanups.
- `Backups::open` marks `writing` checkpoints `failed` and cleans their
  copies where reachable. Unreachable copies stay pending.
- Unknown upload outcomes stay unresolved until the account is available.

**Test criterion (M4-0b).** Two starts are compared:
- (A) one start with the plugin;
- (B) one start without it, on copies of the same pre-start database.

Every row must be identical except:
- rows on the affected accounts that (A) moved to `absent` and (B) left
  pending;
- the capacity reservations on the affected accounts, which (B) keeps for
  exactly those objects, because they still take up space (correction,
  M4-0b-2);
- the cleanup counters.

Starting again with the plugin then makes (B) equal to (A).

**As implemented (M4-0b-2, 2026-12-17).**
- `BackendSet::open` returns the opened backends and, per account, an
  `AccountUnavailable` reason: `PluginMissing`, `PluginDisabled`,
  `ConfigurationMissing` (no `account_storage` or no `account_settings`
  row), `LayoutUnsupported`, or `OpenFailed` with the error text, which
  also covers damaged settings. Only a metadata error fails the start.
- The plugin is checked first, so every account of a missing plugin has
  the same reason, whatever else is wrong with it.
- `serve` prints one line per unavailable account. A backup to such an
  account reports the reason.
- **Settings text.** `account_settings.settings` holds form-encoded
  `key=value` pairs in key order (`serde_urlencoded`, already a
  dependency). Text that is not in exactly this form is refused, not
  repaired.
- `Registry::add_plugin_account` validates through the plugin and writes
  the account, its storage row, and its settings in one transaction. It
  takes only ids of plugins outside the core; localdisk keeps
  `add_localdisk_account` with its root protections.
- The test criterion above is
  `a_start_without_a_plugin_only_leaves_its_cleanup_pending` in
  `tests/availability.rs`.
- **Known gap, not changed here:** localdisk creates its `objects`
  directory when it opens. If a disk is not mounted at startup but its
  mount point directory exists, the account opens as an empty one, and G1
  then reports its objects as `NotFound`. A missing root directory is
  detected.

**M6.** `PluginMissing` and `PluginDisabled` are configuration states.
Until a restart there is nothing to retry. They trigger no backoff storms
and no long-outage auto-repair. The owner may preview and start repair
explicitly. When the plugin returns, the same accounts reopen and their
copies are verified before they count toward a complete mirror again.

## 15. Administration (M4)

- **Descriptor-driven pages.** Host and account pages are built from the
  plugin descriptors. Adding an account means choosing a compiled,
  enabled plugin, filling in its fields, and running `validate` (no
  network). The core then stores the account, its `account_storage` row,
  and its settings in one transaction. It becomes active at the next
  start (section 12).
- **"Check account" is an explicit owner action** and the first provider
  traffic. Before M8 it reaches only localdisk or synthetic plugins. It
  also confirms the provider account identity where a plugin needs one
  (section 10).
- **Each account shows:**
  - plugin id and version;
  - storage identity and confirmed provider account;
  - layout and lifecycle;
  - its availability reason and M6 health;
  - "takes effect after restart" where that applies.
- **Accounts of missing plugins** stay listed. Only safe fields are
  editable: lifecycle, not identity.
- **Installing a plugin** creates no account, changes no mirror policy,
  and sends no traffic.
- **Credentials stay separate.** Provider credentials (section 13) are
  separate from owner sessions and device credentials. Device credentials
  never reach account administration.

**As implemented (M4-3, issue #7, 2026-12-21).** `src/http/accounts.rs`
with `templates/hosts.html`, `host.html`, and `account_form.html`:
- `/admin/hosts` lists hosts and the plugins of the build (id, version,
  default failure domain, enabled in this run); a new host's failure
  domain is prefilled with the first enabled plugin's hint.
- A host's page lists its accounts: plugin id and version (or "not in
  this build" / "disabled in this run"), storage identity, provider
  account, layout, lifecycle, availability in this run (opened, the
  `AccountUnavailable` reason, "no data until its provider account is
  confirmed", "takes effect after restart", or no data key yet), and
  the last capacity check. M6 health does not exist yet.
- `/admin/hosts/{id}/add/{plugin}` renders the plugin's fields (text,
  integer, bool and choice as selects, local path); the values go through
  `Registry::add_account`: the plugin's `validate`, then one transaction.
  Localdisk accounts keep `add_localdisk_account`'s root checks. A
  refused form comes back with the values and an error at each field.
- Enable and disable are the lifecycle changes offered, also for
  accounts of missing plugins.
- "Check account" works only on an account opened in this run: it
  records the backend's quota and capabilities in the capacity ledger
  and, where the plugin needs one, confirms the provider account. Both
  take effect at once; nothing else on these pages reaches storage.

## 16. Security and trust

Build-time plugins are **trusted code**, not sandboxed extensions:
- A plugin runs in the server process with its privileges. It can read
  the state directory, the key file, the database, memory, and the
  network.
- The trait limits what a well-behaved plugin is *given*: its own account's
  configuration and, from M6, its own credential handle. It never gets
  the data key, database handles, the namespace, or other accounts. This
  is not isolation.
- A disabled compiled plugin is not a sandbox.
- Build scripts and procedural macros execute during `cargo build`. Build
  where the builder has no access to server state, keys, or credentials.
- A malicious dependency can compromise the build or the server.
  `forbid(unsafe_code)` in a plugin does not cover its dependencies.

Required practice:
- explicit sources (`allow-git`, pinned `rev`);
- reviewing the plugin source and the `Cargo.lock` diff on every change;
- `cargo deny` and `cargo audit` on the deployment;
- deliberate updates only.

The core's license policy and source rules stay as they are; widening the
license list stays an owner decision. No secrets go into manifests,
generated sources, command lines, or logs.

## 17. Backup, restore, and deployment recovery

The ADR 0008 checkpoint format and procedure are unchanged:
- **Checkpoints carry plugin data:** `accounts`, `account_storage`,
  settings, and, from M6, encrypted secrets under D3 (a).
- **Restore without a plugin works.** A binary lacking a referenced plugin
  restores fine. Those accounts are unavailable with `PluginMissing`, and
  `cloude_pool plugins --state-dir` names what is missing.
- **Pre-0008 checkpoints** restore through the normal migration path, and
  M4-0b tests this (section 11).
- **Restore from plugin-backed destinations (M8).** It uses the plugin
  factory without the database. The storage identity and settings come
  from an operator file, and credentials are entered at restore time,
  never only from inside the backup (ADR 0001 section 5).
- **Keep outside the pool:**
  - the recovery key;
  - the deployment project and its `Cargo.lock`;
  - a `cargo vendor` archive of the selected plugin revisions;
  - optionally the built executable and its hash;
  - for each provider backup destination, its plugin id, storage identity,
    and how to obtain its credentials.

  The deployment project holds no secrets.
- **A build record** (core version, compiled plugin ids and versions at
  each start) is useful after a restore but not required. It is proposed
  for M7, not 0008.
- **Interpretation stays fixed.** Storage identity and layout are
  immutable. A plugin update cannot silently reinterpret persisted object
  names.

## 18. Slices: what M4-0a/b must resolve and what waits

**M4-0a: SDK and composition.** No migration and no storage behavior
change for localdisk.
- Workspace and SDK crate; the F2/F3 API changes; re-exports.
- The capabilities of section 6.2:
  - add `read_after_write` and `settled_put_absence`;
  - `put_shard` uses G4 instead of `consistent_listing`;
  - localdisk claims G3-G5.
- Fix F13: an error after publication is `UnknownOutcome`. Add a test that
  injects a failure after the link, with a test-only hook or the fault
  wrapper.
- `PluginInfo`, `BackendPlugin`, and `PluginSet` (grammar, duplicates);
  localdisk as the built-in plugin.
- The CLI moved into the library.
- The reusable, capability-aware contract suite.

**M4-0a as implemented (2026-12-10).** Everything listed above exists;
evidence in `docs/verification.md`. Where the code differs from the
illustrative shapes in sections 5-8:
- **Put-error classification lives in the SDK**, not in core wildcard
  arms: `BackendError::put_needs_reconciliation` (true only for
  `UnknownOutcome` and `AlreadyExists`) and `is_retryable` are exhaustive
  `match`es inside the SDK, so a new variant cannot compile without being
  classified. `put_shard` and the backup envelope use it; `put_shard`
  retries an unfound ambiguous put only under `settled_put_absence`.
- **Constructors for the `#[non_exhaustive]` types:** `Capabilities::new`
  (no guarantee claimed), `Quota::new`, `ListCursor::new`/`as_str`, and
  `const` builders for `PluginInfo` and `Field`, so plugins can declare
  them as `static`s.
- **Configuration types:** `AccountConfig` (entered text by key),
  `check_fields` (the generic descriptor checks: unknown keys, required
  fields, integer ranges, bools, choices, absolute paths), `Settings`
  (canonical `Setting` values), `ValidConfig`, `OpenRequest`, and
  `OpenError` (`LayoutUnsupported`, `InvalidConfiguration`, `Backend`).
- **Opening:** `BackendSet::open(registry, plugins)` opens every account
  through the plugin its stored id names; the registry's localdisk columns
  map to an `OpenRequest` (`LocalDiskPlugin::stored_parts`). The first
  failure failed the set until M4-0b-2 (F5).
- **Command line:** `cli::run(plugins)` and `cli::run_args(plugins, args)`;
  a set with recorded id errors exits with status 2 before parsing
  arguments or touching state. The "binary startup test" is a library
  test of `run_args` (`tests/plugins.rs`), and since 2026-12-16 also a
  synthetic deployment binary (`tests/plugin_startup.rs`, no harness) that
  runs `cli::run` as a child process per case.
- **The contract suite** (`contract::run`) also refuses a non-empty account
  and one too small for its 1 MiB object, deletes what it created, and
  waits up to 30 s for objects and listings where G3 or G5 is not claimed.
  G4 is not checked there: only fault injection produces an ambiguous put.
  A plugin with a fault hook also calls `contract::settled_put_absence`
  (added 2026-12-16). The core shows that the suite catches violations
  with deliberately broken backends (`tests/backend.rs`).
- **G1 in localdisk** (2026-12-16): a missing object path is `NotFound`
  only after `check` confirms the account's `objects` directory; without
  it, `head`, `get`, and `delete` report an account error.
- **Fault wrapper:** `Faults::set_capabilities` replaces the reported
  claims for tests; by default the inner backend's claims pass through.
- **F13** is fixed with a `#[cfg(test)]` hook in `LocalDisk` that fails the
  directory fsync once.
- **Not in M4-0a:** a `conflicts` hook (section 10); the registry keeps
  its localdisk overlap checks, as before.

**M4-0b: generic registry and availability.**
- Migration 0008 (section 11) and its tests: populated database,
  re-run, injected failure, foreign-key guard, and restore from a pre-0008
  checkpoint.
- A generic account configuration (`account_storage`,
  `account_settings`); an unknown id is not `Corrupt`.
- Per-account opening with reasons, and the startup recovery test
  (section 14).
- `serve --plugins` and `cloude_pool plugins`.
- Restart-based activation (D5).
- Provider-account uniqueness in the schema; the confirmation flow is
  exercised with a test plugin (D6).
- A test-only second plugin in `tests/common`.

**Waits for M6:**
- the shared account-backend registry and in-flight semantics (section
  12);
- enforced operation deadlines (F14);
- the credential handle, `account_secrets`, and the `Secret` field kind
  (section 13, D3 (a));
- `IdentityMismatch`;
- the health model and reasons.

**Waits for M7:** external composition with synthetic plugins, the deploy
tool reconsidered, and the build record.

**Waits for M8:**
- interactive auth flows;
- the G3-G6 and trash characterization of real providers;
- restore from plugin-backed destinations;
- the remaining part of D2: SDK publication and license, before any
  third-party plugin.

## 19. Acceptance criteria

| Criterion | Evidence | Slice |
|---|---|---|
| Core builds and tests with no external plugin | Full gate with `--workspace`, Linux and Windows CI | M4-0a, then every slice |
| Existing localdisk behavior and tests unchanged | All existing tests pass; the suite runs on localdisk and the fault wrapper | M4-0a |
| Put reconciliation depends on G4, not G5 | A test backend claiming G5 but not G4 leaves an ambiguous put `planned`; localdisk behavior unchanged | M4-0a |
| An error after publication is not "absent" | F13 test | M4-0a |
| Duplicate or invalid plugin ids rejected | `PluginSet` tests and a binary startup test | M4-0a |
| Unknown outcomes, cancellation, bounded streaming intact | Contract suite; existing pool tests | M4-0a |
| Migration 0008 preserves everything | Populated-database test: ids, AUTOINCREMENT mark, foreign keys, index and trigger texts, trigger behavior, re-run, injected failure, guard | M4-0b |
| Pre-0008 checkpoints restore | Restore a pre-0008 checkpoint with the 0008 binary, then read the data | M4-0b |
| Storage and provider identities unique | Duplicate storage identity and duplicate provider account refused; unconfirmed accounts not placed | M4-0b |
| Missing plugin changes nothing it should not | Two-start comparison of section 14; reasons reported; reads from other hosts; no placement | M4-0b |
| Restoring the plugin needs no recreation | Same account ids reopen; pending cleanup completes | M4-0b |
| Runtime activation separate from installation | `--plugins` allowlist, disabled reason, unknown-id error | M4-0b |
| Disabled accounts keep reads and cleanup | Disable an account; reads and abandoned cleanup still use it; no placement | M4-0b |
| In-flight work survives backend replacement | Registry test: a get or put started before a replacement finishes on its snapshot | M6 |
| Credential rotation | Synthetic rotating plugin: stale-generation refusal, crash before `replace` leads to `AuthExpired` and reauth, identity mismatch refused | M6 |
| Deadlines enforced | A hanging synthetic backend times out; a timed-out put is unknown | M6 |
| Two independently sourced plugins coexist | Path plus `file://` git fixture in one deployment | M7 |
| A new plugin needs no core change | `git diff` of the core is empty in the M7 test | M7 |
| Incompatible SDK fails clearly | Fixture requiring another SDK major; second-copy fixture | M7 |
| Removing or re-adding a plugin in the build keeps state | Built binaries with and without fixture B | M7 |
| Reproducible resolution and supply-chain checks | `cargo build --locked`, an unchanged `Cargo.lock`, and `cargo deny` with the allowlist | M7 |
| Linux and Windows | M7 composition job on both CI targets | M7 |

## 20. Alternatives, consequences, and open decisions

### Alternatives considered

- **Plugins depend on the core library** (no SDK). The owner chose a
  dedicated SDK instead.
- **SDK in its own repository.** Not now; it can be published from the
  workspace later (the open part of D2).
- **Provider Cargo features** or **`inventory`/`linkme`
  self-registration.** Excluded: a provider list in the core, or
  automatic discovery.
- **`build.rs` registration, a custom installer, a private registry, or
  runtime API negotiation.** Not needed (sections 7-9).
- **Plugin configuration as new columns of `accounts`.** Replaced by
  separate tables (section 11). This keeps the rebuild to one CHECK and
  keeps localdisk untouched.
- **`legacy_alter_table` or `writable_schema` for 0008.** Rejected
  (section 11).
- **A shared mutable backend registry in M4.** Deferred to M6 (section
  12).
- **Dynamic libraries, WebAssembly, IPC.** Excluded by the owner.

### Consequences

- A two-package workspace; the checks gain `--workspace`.
- Migration 0008 is a no-transaction table rebuild. That is the most
  delicate schema change so far, hence the test list.
- Accounts and settings take effect at restart until M6.
- Put reconciliation becomes stricter for backends that do not claim G4.
- The trust boundary is the build, not the process.

### Owner decisions D1-D6 (2026-12-10)

All six were decided by the owner on 2026-12-10. They are recorded here
with what each one fixes.

- **D1: dedicated SDK crate, two-package workspace.** Accepted. The core
  repository becomes the `cloude_pool` package plus the
  `cloude_pool_backend` SDK, amending the one-package rule of ADR 0002.
  The alternative, plugins depending on the core library, is rejected.
- **D2: SDK distribution.** Accepted as recommended. Through M7, plugins
  declare the SDK as a version requirement, and deployments (and plugin
  repositories) supply it with `[patch.crates-io]` from the core
  repository at the same revision as the core. Deployment checks verify
  the SDK's source in `Cargo.lock`.
  - Still open, before the first third-party plugin and at the latest at
    M8: publish the SDK on crates.io, or put it in a public repository,
    and choose its license.
- **D3: provider secrets.** Option (a): encrypted in the metadata database
  (`account_secrets`) under an HKDF key derived from the data key, with
  its own domain. Checkpoints carry them. Credentials for reaching backup
  destinations are always supplied separately at restore time. It is
  implemented in M6 (section 13).
- **D4: runtime enablement.** Every compiled plugin is enabled by default.
  `serve --plugins ID[,ID...]` optionally restricts the set, and an id
  that is not compiled is a startup error.
- **D5: restart-based account activation, temporary until M6.** Accepted
  on the owner's understanding, which is correct, that this is only for
  now and M6 replaces it. Scope:
  - **M4-0b to M5:** new accounts and changed account settings take effect
    at the next start. Lifecycle toggles (enable, disable) apply at once,
    as today.
  - **From M6:** the shared account-backend registry (section 12) applies
    new accounts, settings changes, credential replacement and
    reauthentication, and reconnection while the daemon runs. In-flight
    operations keep their instance.
  - **Always a rebuild or restart, by design:** changing which plugins
    are compiled in (rebuild; owner decision of section 2) and changing
    the `--plugins` allowlist (restart).
- **D6: one pool account per provider account, pool-wide.** Accepted.
  `UNIQUE (plugin_id, provider_account)` across the pool. An account whose
  provider identity a plugin requires is not placed until that identity is
  confirmed. Accounts in one provider account are never treated as
  independent shard destinations.
