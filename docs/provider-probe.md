# Provider feasibility and probe - late-stage specification

Status: not implemented. Real adapters, live credentials, cloud uploads, and
provider experiments begin at **M8, after M7 offline acceptance**. Real adapters
are build-time plugin crates in external repositories that implement the SDK
contract ([ADR 0012](decisions/0012-hoster-plugins.md)); the probe is generic
core code that runs against any compiled plugin. The production
probe will be Rust and consume the same account interface as the daemon. Do not
start by implementing a provider probe or extending the Python reference adapter.

## What to build first instead

M1-M7 implement localdisk and deterministic faults plus the actual namespace,
format, data plane, auth, DAV/mount, UI, mirrors, lifecycle, and recovery. Their
contract/failure tests need no real cloud account. Keep provider unknowns explicit;
local success does not prove a future provider will fit the contract.

## M8 questions per candidate

| Question | Evidence needed |
|---|---|
| Is intended multi-account use permitted? | Current official policy/API docs; owner-approved account setup |
| Do complete encoded objects fit? | Account-specific size limits INCLUDING headers/tags/framing |
| What are byte and object-count limits? | Documented limits and bounded measurements, not "unlimited" guesses |
| Are ranged transfers efficient? | Actual transferred bytes and correct response/range semantics |
| What is the consistency model? | Read-after-write, paginated listings, delete visibility, ambiguous outcomes |
| What are auth/refresh behaviors? | Supported flow, coordinated refresh, manual reauth/blocked-state handling |
| What happens on quota/full/rate limit? | Retry metadata, accounting lag, object slots, targeted deletion behavior |
| What throughput is sustainable? | Bounded single/parallel/account tests and observations, not library benchmarks |

A finite object-count run proves a lower bound only. Lack of scaling suggests a
shared bottleneck but does not identify account/IP/provider/client/network cause.
No test can establish long-term account-policy safety or physical durability.
Account counts across hosts need not match; benchmark each topology independently.

## Safety and authorization

Use dedicated permitted test accounts and synthetic data. Require explicit
owner approval plus a maximum for uploaded bytes, downloaded bytes, objects,
operations, object size, duration, and parallelism. Count attempts and reserve
worst-case in-flight transfers. Stop before exceeding budgets. Large count,
daily-cap, and outside-endpoint baseline tests require separate opt-in budgets.

Use a unique run ID and persist an ownership manifest before side effects:
account, stable object key, attempt state, and remote ID if known. Reconcile
ambiguous puts before retries. Cleanup deletes only objects positively owned by
that run. Preserve the manifest after interruption; do not delete broad-prefix
matches without ownership evidence or empty unrelated account trash.

Do not log credentials, cookies, tokens, signed URLs, raw provider responses, or
unredacted error bodies. Store credentials outside the checkout with restrictive
permissions; persist rotated tokens atomically through the same secret handling
as the daemon. Stop on blocked/CAPTCHA/manual-action responses. Pause/rate-limit
according to documented Retry-After; expired auth is not an invitation to retry
at high frequency. No bypass of provider controls or terms.

## Proposed commands

These are future CLI shapes, not runnable commands in this archive:

```text
cloude-pool probe check   --run-id ID --budget-file FILE
cloude-pool probe size    --run-id ID --budget-file FILE
cloude-pool probe range   --run-id ID --budget-file FILE
cloude-pool probe speed   --run-id ID --budget-file FILE --mode single
cloude-pool probe count   --run-id ID --budget-file FILE --object-cap 100
cloude-pool probe cleanup --run-id ID --budget-file FILE
```

Budget flags/config must have validated finite values. Configuration, dependency
selection, report schema, and exact exit codes are M8 implementation tasks.
Reports should record adapter/tool versions, account tier, observation date,
redacted configuration, attempts, transferred bytes, latency, failures, and cleanup
status. Keep raw reports outside Git and summarize findings in reviewed docs.

## Plugins and the probe

- **Contract suite first.** A provider plugin passes the SDK contract suite
  against offline HTTP fixtures in its own repository before any live run.
- **Live runs use the generic probe,** never the contract suite's fixed
  object names in a shared account.
- **Every report names the build:** plugin id, plugin version, source
  revision, SDK version, and core version. Reports are for that build
  only.
- **Each build's test plugins are explicitly selected,** never fetched
  automatically.

## Experiment sequence

Start with a tiny check: account check, quota, owned put, list, byte-verified get,
range, scoped delete, and observed quota/listing reconciliation. A slow quota
update is unresolved accounting, not authority to empty trash. First pass the
same offline adapter contract tests used for localdisk.

Then, separately authorized: representative complete object sizes around the
chosen format budget, small bounded object counts, byte ranges including frame
boundaries and EOF, and bounded single-account/parallel/multi-account traffic.
Skip advertised boundaries exceeding memory/byte budgets rather than allocate
an unbounded maximum-sized object. A whole-object download sliced locally is
not evidence of efficient remote Range support.

Reject unsuitable hosts or explicitly revise future-format/profile decisions.
Do not silently re-encode existing stripes differently on each mirror, weaken
account-loss protection, or label unknown quotas unlimited. A newly smaller host
must not globally resize other hosts' data. Any format migration requires its
own versioned plan, fixtures, and preservation of old decoders.

## Acceptance

Live provider integration is not done until repeated requests, pagination,
auth-refresh races, rate limits, full quota, successful-but-unanswered upload,
restart reconciliation, and owned cleanup have evidence. M9 then repeats the
relevant auth/mount/mirror/recovery scenarios against real providers. Synthetic
local tests remain the fast default regression suite.
