# Unavailable accounts, hosts, and recovery

Status: state model and test matrix, implemented slice by slice in M6 ([ADR 0014](decisions/0014-outages-repair-and-reclamation.md)
says what exists). Implement with local fault injection in M6 and exercise end-to-end in M7; only then validate real provider mappings.
A failure report is evidence about availability, not permission to delete data.

## Contents

1. Independent state dimensions
2. Response matrix
3. Read/write behavior and protection
4. Retry and recovery sequence
5. Repair, drain, and reappearing accounts
6. Notifications and operator controls
7. Deterministic acceptance scenarios

## 1. Independent state dimensions

Avoid one enum where an account must be only FULL or AUTH_EXPIRED: it can be both.
Persist orthogonal dimensions and derive an effective read/write eligibility:

| Dimension | Example values |
|---|---|
| Authentication | valid, expired, reauth-in-progress, blocked/manual-action |
| Reachability | healthy, suspect, unavailable; last success and next probe |
| Capacity | known free/reserved bytes and slots, full, unknown |
| Lifecycle | active, draining, disabled, declared-lost, removed |
| Backend availability (ADR 0012) | opened; plugin missing from this build; plugin disabled at runtime; open failed; layout unsupported |
| Per-copy integrity | verified, unverified, corrupt, positively missing, cleanup-pending |

A host's display aggregates its accounts plus host configuration and provider
failure domain. Marking one account temporarily unavailable does not remove its
identity, credentials, placement rows, desired mirror targets, or historical
verification. Provider errors map into this model only after adapter-specific
interpretation; a single HTTP status alone need not prove a global account loss.

## 2. Response matrix

| Condition | Reads | New writes | Immediate response | Repair/removal policy |
|---|---|---|---|---|
| Healthy, capacity available | Eligible | Eligible | Normal limits | No repair |
| Quota or object slots full | Existing data still eligible | Exclude for affected placement | Refresh quota later; show full/backlog | Do not move/delete healthy data automatically |
| Expired auth / failed refresh | Exclude affected account | Exclude | Stop auth retry storm; notify owner; preserve rows | No automatic mass rebuild for logout |
| Network timeout / provider 5xx | Fall back; deadline-bound probe later | Pause affected attempts | Backoff + jitter + circuit breaker | Retry; do not declare permanent loss |
| Rate limited | Pause affected operations | Pause | Respect Retry-After; bounded concurrency | No rebuild to evade provider limits |
| Blocked / CAPTCHA / suspension | Exclude until resolved | Exclude | Stop automation; require owner action | Never bypass controls; long-term loss needs explicit decision |
| Positively missing object | Use other indexes/copies | Other objects unaffected unless broader evidence | Record copy-level absence | Reconcile consistency window, then repair this copy |
| Corrupt/truncated shard | Never return unverified plaintext | Quarantine suspect copy | Verify identity; report integrity event | Copy/reconstruct from verified sources |
| Draining account | Read while available | No new placement | Preview capacity; copy/verify replacements | Retire old copies only after commit and safety gate |
| Declared lost account | Ineligible | Ineligible | Record explicit loss and impacted versions | Repair elsewhere if k valid indexes remain |
| Entire host unavailable | Other hosts/mixed verified indexes | Other desired eligible hosts only | Host-level circuit breaker and aggregate alert | Never advertise complete protection on unreachable copies |
| Fewer than k unique healthy indexes | Cannot serve affected stripe now | Unrelated writes may still work | 503/unavailable; retain all evidence/data | Do not fabricate bytes or mark file absent |
| Unknown quota/capabilities | Known existing data may read | Only under explicit safe reservations/probe evidence | Show unknown, not unlimited | Do not infer destructive GC from quota differences |
| Plugin missing from the build, or disabled at runtime | Exclude the account; other copies | Exclude | Report the precise reason per account and host; nothing to retry until a restart | No automatic repair, retirement, or loss; owner may start repair explicitly; reconcile when the plugin returns |

A 404 from an authenticated correctly scoped object lookup can still be an
eventual-consistency observation after a recent upload. Reconcile intent and
provider semantics before deciding permanent absence. Failed/partial listings
cannot prove that every missing-from-list object was deleted.

## 3. Read/write behavior and protection

For each stripe, enumerate currently usable verified copies by unique shard
index and matching version/format identity. Prefer healthy hosts by configured
priority; hedge only within bounded transfer budgets. Reconstruct from any k
valid distinct indexes across hosts. Two copies of index 0 count once.
Authentication/availability failures are not namespace 404s.

With complete 3+2 placement on five distinct accounts, any two of those accounts
can be unavailable and that host's stripe remains reconstructable. Three failures
among those five can make that stripe unavailable there; another host can still
supply it. More total accounts do not automatically add parity to existing
stripes. A host with spare eligible accounts can repair; a five-account host
losing one has only four remaining and cannot restore a complete 3+2 mirror on
itself without an added/recovered account. No automatic co-location workaround.

For writes, use only desired targets that can place the profile with distinct
accounts, capacity reservations, and known effective object limits. Default
server acknowledgement still needs the entire file complete on one SAME host.
If no eligible target has space, use a capacity failure; if targets are temporarily
unreachable/auth-expired, report retryable unavailability. Unknown failures do
not justify silently changing k/m or saying a staged version is committed.

Directory listings remain based on committed namespace metadata and can show
unavailable file status. Do not remove filenames simply because their contents
cannot currently be reconstructed. Cache reads must be verified and pinned
correctly, and must not hide that cloud protection is degraded.

A missing or disabled plugin ([ADR 0012](decisions/0012-hoster-plugins.md)
section 14) is a configuration state of this binary, not an observation
about the provider:
- By itself it changes no account, identity, settings, lifecycle,
  capacity observation, mirror target, or backup setting.
- It never becomes `NotFound`, an absent copy, loss, or a long-outage
  repair trigger.
- Unrelated startup recovery still runs: staged versions are abandoned,
  reservations released, and interrupted checkpoints marked failed. Only
  the cleanup of objects on the affected accounts stays pending.
- When the plugin is back, the same accounts reopen and their copies are
  verified before they count toward a complete mirror again.

## 4. Retry and recovery sequence

Use bounded exponential backoff with jitter and a configurable cap, deadlines,
provider Retry-After, per-account and per-host concurrency, and persistent
next-attempt metadata. Use a fake clock in tests; no minutes-long sleeps in CI.
Do not choose permanent outage durations here as universal provider facts.

On an expired token, allow one coordinated supported refresh attempt; concurrent
operations share its result instead of refreshing independently. If it fails,
mark login required and stop high-frequency data retries. Provider login is
separate from the owner's browser login and mount-device credentials.

After reauthentication or restored connectivity, perform a bounded check and
reconcile known object identities/upload intents. Verify needed copies before
restoring complete-mirror claims. Resume valid backlog/jobs respecting current
policy generation, tombstones, locks/pins, and quotas. Reject stale queued work.

A configurable long-outage threshold creates an alert and repair preview, NOT
an automatic permanent-loss declaration. The owner can wait, reauthenticate,
repair selected data elsewhere, add a replacement account, or explicitly declare
loss. An optional automatic long-outage repair policy must be opt-in, budgeted,
and source-preserving; it does not delete the returning account's records.

## 5. Repair, drain, and reappearing accounts

For a missing or declared-lost copy, first fetch the identical shard from another
verified mirror, otherwise reconstruct from k distinct valid indexes. Choose a
destination account on the target host that holds no other index of that stripe.
Reserve capacity before upload, verify the result, commit the new copy row, then
retire the old row only when safe. Track both rows during the overlap.

If no distinct destination exists, leave the repair visibly blocked. Another
host may still keep the file readable; this is not full restored protection.
A request to drain an account should fail preflight when safety cannot be met;
a later loss of capacity leaves an accepted drain paused/resumable, not destructive.
Whole-host removal and per-file mirror removal share the same last-copy rules.

Keep immutable upload names and ownership records for success-with-lost-reply
cases. Prefer reconciling an existing object before retrying an ambiguous put.
Persist intent before side effects so interrupted jobs can safely resume. Bound
unresolved attempts; they are neither automatically valid copies nor disposable
orphans.

When a lost/offline account returns, it may contain old, excluded, or tombstoned
versions. Do not resurrect them or count unverified bytes as current. Reconcile
against committed metadata, current targets, and explicit deletion intent. Retire
only positively owned objects after grace and source/liveness checks. Never
purge account-wide trash or unrelated provider data. Checkpoint/tombstone recovery
must prevent stale backups from undoing deletions without an explicit operator
salvage action.

## 6. Notifications and operator controls

Show which files/directories are currently unavailable, readable but degraded,
or missing desired mirrors. Deduplicate account/host incidents, record first/
last occurrence and next retry, and provide reauthenticate, pause, retry, repair
preview, drain preview, or declare-loss actions as applicable. A whole-host
outage should not flood the owner with one identical alert per shard.

Record sanitized audit events for auth/device changes, mirror-policy changes,
confirmed removal/drain/loss, and restore. Do not log credentials or signed URLs.
An optional webhook transport is not needed to complete the local UI/incident
logic; test its payload with a local receiver before any external notification
service. Do not promise a keepalive read prevents provider inactivity deletion.

## 7. Deterministic acceptance scenarios

| Scenario | Required outcome | Shown by |
|---|---|---|
| Hosts A=5, B=8, C=13; fixed 3+2 | Independent five-account placement per host; no global width | `placement`: hosts_are_planned_independently_and_undersized_hosts_reserve_nothing; `soak` (6, 8, 13) |
| One/two selected accounts lost on complete host | Reads restore exact bytes; reduced protection reported | `scrub`: two_lost_accounts_are_rebuilt_and_three_fail_visibly; `pool`: placement_protection_counts_only_available_accounts |
| Three selected accounts unavailable; other host complete | Reads use other host; affected host not called complete | `scenarios`: three_accounts_out_leave_the_other_host_serving |
| Fewer than k distinct indexes pool-wide | Visible unavailable state, no corruption/empty substitution | `scenarios`: three_accounts_out_leave_the_other_host_serving; `dav`: dav2_unreadable_content_is_refused_before_headers |
| Same index on three hosts | Count once for reconstruction | `pool`: distinct_indexes_from_different_hosts_combine |
| A full account also has expired auth | Both states retained; login does not pretend space exists | `health`: full_and_logged_out_are_independent_and_survive_a_restart |
| One account auth expires amid parallel I/O | Coordinated refresh; bounded fallback; no mass rebuild | `secrets`: only_the_current_generation_is_replaced; `health`: failures_of_one_burst_count_once |
| Whole host outage / 429 burst | Host-level backoff; no retry or repair storm | `health`: a_whole_host_outage_causes_few_requests_and_no_repair, retry_after_is_respected_and_backoff_grows |
| Corrupt shard and healthy mirror | Reject corrupted bytes; repair from verified source | `scrub`: damage_is_found_never_returned_and_repaired_from_the_healthy_mirror |
| Upload succeeds but reply disappears | Reconcile intent; no duplicate commit or blind endless puts | `pool`: ambiguous_uploads_are_reconciled_not_duplicated |
| Ambiguous put on a backend without settled absence (ADR 0012 G4) | Stays unknown; `head` NotFound is not taken as proof; reconciled later | `pool`: an_unfound_ambiguous_upload_is_retried_only_under_settled_absence |
| Backend operation hangs | Outer deadline expires; a put becomes an unknown outcome; health records unavailability | `health`: a_hanging_operation_times_out_and_its_account_goes_out, a_timed_out_put_is_never_taken_for_absent |
| Credential rotated, then crash before it is stored | Account reports expired auth after restart; owner reauthenticates; no repair or loss | `secrets`: a_token_lost_in_a_crash_needs_a_login_and_repairs_nothing |
| Reauthentication as a different provider account | Credential refused; account keeps its identity | `secrets`: a_credential_of_another_provider_account_is_refused |
| Insufficient spare accounts during drain | Block/pause safely; do not co-locate indexes | `leaving`: a_drain_without_a_destination_is_refused_or_waits |
| Two removal jobs race | Retirement reservations prevent deletion of all safe mirrors | `mirror_actions`: of_two_competing_removals_only_one_is_accepted |
| Host removed from one directory then returns | Exclusion persists; cleanup resumes; no new backfill | `mirror_actions`: cleanup_on_an_offline_account_stays_pending_until_it_returns, removing_a_host_deletes_its_copies_and_nothing_brings_them_back |
| Rename/delete during repair | Generation/tombstone checks fence stale effects | `scenarios`: a_rename_or_delete_during_a_repair_leaves_nothing_stale |
| Process killed at each copy/commit/delete boundary | Resumable job; old source remains until safe retirement | `job_crash` (all: a kill at every provider call of each job); `pool_crash`; `delete_failures` |
| Restore while old token was revoked | Old auth does not return; data and mirror policy recover | `auth`: a_restored_database_revokes_every_session_and_device; `backup`: a_local_backup_restores_the_tree_keys_and_content |
| Plugin removed from the build, then restored | Rows unchanged; reason shown; reads from other hosts; no placement or repair; same accounts reopen later | `availability`: every_account_opens_on_its_own_or_has_a_reason, unavailable_accounts_get_no_data_and_their_files_are_not_missing |
| Restore into a binary lacking a referenced plugin | Restore succeeds; affected accounts unavailable with reason, not lost | `availability`: a_restore_without_a_plugin_loses_nothing |
| Staging disk full or stalled read | Admission/backpressure; bounded resources; previous version safe | `scenarios`: a_staging_disk_that_takes_nothing_keeps_the_previous_version; `dav`: on_the_wire_an_upload_that_stops_sending_times_out, concurrent_uploads_and_copies_are_bounded |

"Shown by" names a file in `tests/` and tests in it. `tests/soak.rs` mixes most
of them in an order drawn from a seed. They run on local accounts with the actual
core logic; M8-M9 then verify that real provider mappings exhibit the intended
behavior. Results are in `docs/verification.md`.
