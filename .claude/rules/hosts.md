---
paths:
  - "src/hosts/**/*.rs"
  - "src/hosts.rs"
  - "src/probe/**/*.rs"
  - "src/probe.rs"
  - "tests/**/*.rs"
---
# Account/backend boundary

M1-M7 use localdisk and deterministic faults only. Real provider adapters and
probes start at M8 after local acceptance. Do not read live credentials or send
storage-provider traffic without explicit permission even then.

Read the actual Rust backend trait once it exists; the removed Python shape
is a historical reference, not the new contract. Keep provider SDK/auth quirks
inside hosts. Distinguish finite, unknown, and unlimited limits and account-
specific capabilities. Support bounded streaming, cooperative cancellation,
ambiguous upload reconciliation, pagination completeness, retry metadata, and
typed outcomes. A cancelled request does not prove a put did not succeed.

Hosts can have unequal account counts. Test 5/8/13 plus undersized cases. A failed
list or auth check is not missing-data evidence. Do not infer integrity from list.
Only delete positively owned objects; never purge unrelated account trash.
Redact secrets before errors/logging. Local correctness tests do not establish
provider performance, allowed account use, or physical cloud durability.
