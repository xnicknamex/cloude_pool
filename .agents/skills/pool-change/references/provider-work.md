# Backend and provider workflow

0. Hosters are build-time Rust plugins (ADR 0012):
   - Real provider plugins live in external repositories and depend only on
     the backend SDK. The core never gains provider modules, features, or
     lists.
   - Plugin work in this repository is limited to the SDK, the registry,
     localdisk, and synthetic test plugins.
   - Never download or build an external plugin without authorization.
1. Establish roadmap phase and whether scope is research, local contract, or
   production integration. Before M8 work on localdisk/faulty and typed contract
   tests, not live adapters or provider probes. Read actual Rust code when present;
   the removed Python prototype is not a contract; see docs/architecture.md section 4.
2. For permitted documentation-only research, use official API/policy sources
   and separate documented limits, unknowns, and measurements. It is not a live
   test. At M8, verify permitted use before obtaining/using test credentials.
3. Keep host-specific SDK/auth/error handling within the host boundary. Cover
   streaming/cancellation, effective limits, unknown/finite/unlimited quotas,
   ranges, pagination, transient errors, retry-after, refresh coordination,
   ambiguous successful puts, and scoped deletion. NotFound only for a
   positively missing object on a reachable, authenticated account; open
   sends no traffic; object-name mapping is fixed by the account's layout.
   Run the SDK contract suite (capability-aware) before any live probe.
4. Use synthetic HTTP fixtures and temporary local accounts first. Normalize
   errors without leaking raw responses, tokens, signed URLs, or account secrets.
5. For live M8 work, require separate explicit authorization and budgets for
   attempts/objects/bytes/time/concurrency, plus an owned-run manifest. Never
   delete unrelated data or bypass provider controls. Stop on manual-action states.
6. Run actual checks and report exact outcomes. Local mocks do not prove cloud
   persistence, performance, policy eligibility, or long-term account safety.

Output: phase/scope, evidence/capabilities, contract gaps, proposed/touched files,
actual tests, and remaining gate. Do not provide a runnable fake probe command.
