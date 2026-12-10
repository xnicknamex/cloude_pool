---
paths:
  - "src/hosts/**/*.rs"
  - "src/hosts.rs"
  - "src/probe/**/*.rs"
  - "src/probe.rs"
  - "tests/**/*.rs"
---
# Account/backend boundary

M1-M7 use localdisk, deterministic faults, and synthetic test plugins only. Real provider adapters and
probes start at M8 after local acceptance. Do not read live credentials or send
storage-provider traffic without explicit permission even then.

Read the actual Rust backend contract: the SDK crate `backend/src/`
(`cloude_pool_backend`, ADR 0012; re-exported from `cloude_pool::hosts`).
Its contract suite (feature `contract`) is the check every backend runs.
The removed Python shape is a historical reference, not the contract.

Hoster plugins (ADR 0012):
- Real hosters are build-time Rust plugin crates in external repositories.
  The core gets no provider modules, provider Cargo features, or provider
  lists, and a new hoster needs no core change.
- A plugin implements behavior; it is not a host or an account. Its id is
  declared by the plugin and stored as data. Account location and layout
  are immutable.
- A missing or disabled plugin makes accounts unavailable with a reason.
  It never becomes NotFound, absence, loss, deletion, or repair.
- Plugins are trusted code, not a sandbox.
- Never download or build external plugin code without authorization.
- NotFound is authoritative absence. A put error other than UnknownOutcome
  means nothing was or will be published. Settled absence after an
  ambiguous put and listing consistency are separate capabilities (ADR
  0012 section 6.2).
- Storage identity and provider account are immutable. Pool accounts
  never share a provider account, and a new credential cannot redirect an
  account. Plugins never get the database or keys, only their own
  account's credential handle.

Keep provider SDK/auth quirks inside the plugin. Distinguish finite, unknown, and unlimited limits and account-
specific capabilities. Support bounded streaming, cooperative cancellation,
ambiguous upload reconciliation, pagination completeness, retry metadata, and
typed outcomes. A cancelled request does not prove a put did not succeed.

Hosts can have unequal account counts. Test 5/8/13 plus undersized cases. A failed
list or auth check is not missing-data evidence. Do not infer integrity from list.
Only delete positively owned objects; never purge unrelated account trash.
Redact secrets before errors/logging. Local correctness tests do not establish
provider performance, allowed account use, or physical cloud durability.
