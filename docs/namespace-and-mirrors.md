# Directories, admin display, and mirror management

Status: planned behavior. This document turns the owner's directory/admin and
per-file/per-directory host controls into an implementable model. It refines the
old "every host mirrors everything" rule without changing identical shard bytes.

## Contents

1. One authoritative namespace
2. Policy inheritance
3. Desired state versus actual copies
4. Admin display
5. Start mirroring and repair
6. Remove a host safely
7. Rename, copy, delete, and concurrent changes
8. Proposed management API
9. Acceptance cases

## 1. One authoritative namespace

Persist inodes with stable IDs, parent ID, name, kind (file/directory), timestamps,
and for files a pointer to the visible committed version. Unique sibling names,
valid parent types, no cycles, and protection of the root are database/service
invariants. A directory is not inferred solely from children or provider prefixes.
Empty directories survive restart and recovery.

The browser, WebDAV, and jobs reference the same objects/services. A directory
rename updates namespace relationships, not every shard's stored header. Provider
object names remain opaque and need not reproduce user paths. File data versions
are immutable; namespace metadata and mirror policy have monotonic generations.

## 2. Policy inheritance

The pool root has an explicit initial target-host set, normally all configured
hosts. Adding a host offers an explicit root-target/backfill preview, enabled by
default to preserve the original all-host intent. It is not a request to add an
account to every other host. Disabling a host pauses work; it does not erase its
desired membership or remove its recorded copies.

Each directory or file can have one of three choices PER HOST:

| Choice | Meaning |
|---|---|
| Inherit | Use the nearest ancestor's effective choice |
| Include | This node targets this host even if an ancestor excludes it |
| Exclude | This node does not target this host even if an ancestor includes it |

Compute the effective target set from root to node, applying deeper overrides.
Persist explicit include/exclude rows; absence means inherit. A new child inherits
current parent choices. A file can include a host excluded by its parent; the UI
shows that exception. A host not in the effective target set is intentionally
excluded, not a missing mirror to repair automatically.

Example:

```text
/                    targets A, B, C
/Photos/             excludes C              -> A, B
/Photos/important/   includes C              -> A, B, C
/Photos/temp.dat     excludes B              -> A
```

Changing a directory applies to inherited descendants, now and in the future.
Preserve explicit descendant overrides by default. A separate "apply to all
current descendants, replacing their overrides" action requires a preview and
confirmation. Display affected files/bytes, preserved exceptions, blocked hosts,
and planned removals before either operation. Use stable IDs and generations,
not an unprotected path list that changes under a background job.

Record policy updates plus durable reconciliation intent in one metadata
transaction. Large recursive actions need resumable traversal and a stable
policy/subtree snapshot or equivalent generation fencing; do not perform cloud
I/O while holding a whole-tree transaction. Concurrent child creation resolves
against the newly committed effective policy. Recheck generations at effects.

## 3. Desired state versus actual copies

Keep these separately visible and stored:

- Desired: effective targets for an inode/version at a policy generation.
- Actual: physical shard copies, account IDs, integrity evidence, last observed
  availability, and pending/ambiguous upload or deletion attempts.
- Progress: queued/running/blocked jobs and reasons, not invented completion.

For each version/host, useful dimensions are `desired`, `complete_on_record`,
`currently_recoverable`, `currently_writable`, `verified_at`, and `job_state`.
Derived labels can be complete, replicating, degraded-readable, unavailable,
blocked-capacity, blocked-account-count, excluded, or cleanup-pending.
An expired account can make recorded copies unavailable without proving them
missing. A host is not fully complete just because any k shards currently read.

A complete mirror has every required k+m shard index of every stripe on distinct
accounts on that host, with accepted identity/integrity evidence. A readable but
degraded mirror has at least k indexes per stripe but lacks complete protection.
Mixed-host readability is separate from the count of independently complete
mirrors. Empty files/directories rely on committed namespace/manifest state,
not nonexistent payload-shard counts.

Fixed 3+2 examples: hosts with 5, 8, and 13 usable accounts each choose five
locally. A host with four cannot complete that stripe; a host with three can
complete a 1+2 small-file stripe. Account count, quota/object slots, object size,
repair reserve, and temporary state all affect eligibility independently.
No automatic co-location or global-width change is permitted.

## 4. Admin display

The main view is a paginated directory browser with breadcrumbs, file/directory
name, type, logical size, modified time, availability, desired host set, verified
coverage, exceptions, and relevant job progress. Do not load an unbounded whole
filesystem into one response. Escape labels and filenames. Require owner login.

**As implemented (M4-1, issue #5, 2026-12-21).** `/admin/files/<path>`
lists a directory in pages of 100 entries, linked by a cursor, with
breadcrumbs, name, type, logical size, and modified time; a file's page
shows its size, modification time, and a download link to `/dav`. Paths
are decoded exactly like `/dav` request paths, so a path the mount
refuses is refused here too. New folder, rename (same directory), move
(into a named directory), and delete (with the subtree) are POST forms
to `/admin/files-do/*` with the session's CSRF token from our own
origin. Each change runs through the namespace services `/dav` uses, as
the owner's session: the fence is re-checked and mount clients' locks
are honored in the change's transaction (423 otherwise). A change names
the entry as its page showed it (node id and current version, a
`NodePin`); an entry replaced or replaced since is refused with 409. The
browser never replaces an existing entry. Availability, desired hosts,
coverage, and jobs come with M4-2 and later milestones.

**As implemented (M4-2, issue #6, 2026-12-21).** A file's page shows its
current version (id, commit time, profile, stripe count) and its
protection: the fewest distinct shard indexes any stripe has stored on
accounts available in this run, against the k needed (`Pool::placement`).
A table per host gives complete, "complete, N shards on unavailable
accounts", partial, or "no copy" (not placed when written; why is
recorded from M5 on), with stored, outcome-unknown, and failed shards and
bytes; a table per account gives its plugin, availability, shard indexes,
and counts. Shards on unavailable accounts are stored, not missing.
Last verification shows "not tracked yet" (owner, 2026-12-21) until M6;
the mirror backlog is real since M5-4. A folder's page totals its direct children
(folders, files, empty files, bytes; one aggregate, never the subtree),
says "namespace only" when no direct file has content, and shows each
listed file's complete hosts. Per page that is one shard-count query per
listed file (at most 100); a coverage table (M5) would make it constant.

A file detail view shows its current committed version, stripe profile, and:

| Host | Desired? | Coverage/status | Accounts used | Action |
|---|---|---|---|---|
| A | yes | complete; verification time | account labels, expand to shard indexes | remove host |
| B | yes | degraded; one shard unavailable | account label + specific auth/outage reason | reauthenticate / repair |
| C | no | excluded or not targeted | existing retained copies, if any | start mirroring |
| D | yes | blocked: too few distinct accounts | eligible/required count | add account / change target |

This table is illustrative, not evidence that these hosts exist. Show actual
account placements, not only a theoretical placement plan. Expand to stripe/index,
object size, copy state, verification evidence and retry reason. Never expose
credentials or signed provider URLs. A missing shard is not necessarily a missing
host, and an unavailable account is not a deleted object.

For directories, aggregate actual descendants: file and byte counts mirrored on
each host, complete/partial/unavailable counts, accounts used, remaining backlog,
and explicit policy exceptions. Do not imply that every child uses every account
shown in an aggregate. Show the aggregate snapshot time and pagination/freshness.
For an empty directory show "namespace only; no file payload" and its effective
policy; recoverability comes from the namespace backup mechanism.

Include a jobs view with progress by version/bytes/objects, blocked reason,
retry time, cancel/retry actions, and sanitized events. Include a separate host /
account screen for outages, quota, login-required state, and reauthentication.
Directory/file controls must not accidentally remove an entire host configuration.

**As implemented (M5-4, issue #25, 2026-12-22).** The policy editor, its
previews, repair, and the job list are in ADR 0013 section 5. Folder totals
cover the whole subtree up to a limit, above which the page says it did not
count. Sanitized event history, accounts used per folder, and actions
inside the host table (one form with a host choice instead) are not there.

## 5. Start mirroring and repair

When the owner selects a configured host absent from a file/directory target set,
preview the scope and capacity, write an include override/policy generation, and
queue idempotent backfill for existing committed content. New children/new
versions then follow that desired policy. For a selected but incomplete host,
"Repair / retry missing mirror" reconciles only missing or invalid copies.

Source priority: an already verified identical shard on another host, then
verified committed cache, then reconstruct from k distinct verified indexes of
the same stripe/version. Check destination identity/integrity and commit its
placement before counting it complete. Preserve source pins while a job needs
them. Include upload-success/response-loss reconciliation to prevent unbounded
untracked duplicates.

A full, unavailable, or undersized host can remain a desired target with a
visible blocked job. Do not weaken k/m to make the progress bar turn green.
Repeated requests use idempotency keys and converge. Cancellation stops new
work; it does not automatically undo target policy or delete finished copies.
Removing the target is a separate explicit action, so a desired target may be
queued again by later reconciliation after a cancellation.

## 6. Remove a host safely

"Remove host from this file/directory" is NOT namespace deletion, account deletion,
or global host removal. It creates an exclusion (or removes an explicit include
where inheritance gives the intended result) and retires only that scope's
physical copies through the shared storage safety checks.

Recommended operation sequence:

1. Produce a preview bound to inode/version/policy generations and actor. Show
   scope, descendant overrides, affected retained versions, bytes, remaining
   complete mirrors, blocked prerequisites, and expected cleanup actions.
2. Require an authenticated owner confirmation. Persist the desired exclusion,
   operation identity, and reconciliation/retirement intent atomically. Keep
   excluded physical copies protected until the safety preconditions hold.
3. Check all affected committed and retained versions. Require at least one
   surviving complete currently verified/readable host per version by default,
   or more if `min_complete_mirrors` requires it. Count independent failure
   domains when that policy requests independence. Also preserve namespace
   recovery checkpoints and active read/write/repair pins.
4. If needed, establish and verify a surviving desired mirror first. A read from
   arbitrary mixed-host shards does not establish a complete surviving mirror.
   If no safe destination exists, show blocked and do not delete the source.
5. Recheck version/policy generation, credential validity for the action,
   current copy evidence, and retirement reservations before each destructive
   effect. Fence stale jobs and serialize competing removals so they cannot
   each rely on a copy the other is deleting.
6. Delete only positively owned objects after the gate succeeds. Persist cleanup
   intent for offline accounts. Report "excluded; cleanup pending" until actual
   deletion is confirmed. Do not promise data is erased while a provider is offline.

A request that would immediately remove the only safe mirror should be rejected
at preview/confirmation; a later outage may leave an already accepted operation
blocked rather than allow unsafe cleanup. Excluding a target without deleting its
retained physical copies may be offered as a separately labeled action, but must
never masquerade as completed removal/erasure.

The initial product has no convenient force-delete-last-copy shortcut. An explicit
data-loss override would need a separate design, acknowledgement, audit, and tests.
Deleting the logical file intentionally is a different owner action with its own
confirmation, tombstone, and retention policy. The mirror-removal workflow cannot
be used as a disguised file deletion.

**As implemented (M5-3, issue #24, 2026-12-22).** Library only
(`src/mirrors/actions.rs`; pages are M5-4): preview and confirm for starting
and removing, repair, and removal jobs, as ADR 0013 section 4 describes.
Survivors must be complete on record and their objects present; their
content is not read again. Failure domains are not compared: the policy has
no such setting.

## 7. Rename, copy, delete, and concurrent changes

A rename inside the same effective policy is a metadata operation. Moving into
a parent with different inherited policy changes effective targets: preflight
capacity/placement changes, retain the old source copies, and queue reconciliation.
Keep node-local overrides attached to stable inode IDs. A read-write mount can
perform ordinary cross-directory MOVE operations; the service applies the
already-configured destination inheritance without letting the device edit policy
overrides. A successful metadata move may leave a visible migration/backfill job:
retain old physical copies until the new target set is safely established. Reject
invalid/no-target destinations or unsupported unsafe moves with a documented
conflict rather than losing data. Do not require browser login for every normal
mounted rename. Test same-policy and cross-policy moves explicitly.

COPY creates a new logical node under the destination's policy. Do not add
cross-file shard deduplication in the first version; its reference-count and
reclamation complexity needs a separate design. Read-write file operations may
create new content under already configured destination policy, but cannot edit
policy overrides. File deletion creates a tombstone; replication and repair jobs
must recheck it before effects, and returning accounts must not resurrect content.

Mirror jobs apply to current committed versions plus retained versions still
referenced by the operation/retention policy. The preview must enumerate that
scope; do not delete retained data as an incidental current-version action.
An overwritten version can be garbage-collected only after retention and active
reader/repair pins expire. Exclusion never overrides these liveness checks.

A confirmed recursive action must define how new children are handled through
policy inheritance. A child created after the preview cannot accidentally escape
new policy or be deleted using a stale path match. Use versioned policies and
stable node IDs; if a race invalidates a preview, replan and reconfirm destructive
changes. Success of an API request can mean operation accepted, not all copies
already transferred/deleted. Return an operation/job identity and honest status.

## 8. Proposed management API

These routes are design sketches, not implemented endpoints. All require owner
session authentication; mutations require CSRF and concurrency/idempotency checks.
File bytes and ordinary file operations continue through `/dav/` to shared services.

```text
GET   /api/nodes/{id}/children?cursor=...   paginated namespace view
GET   /api/nodes/{id}/placements          actual host/account coverage
GET   /api/nodes/{id}/mirror-policy       explicit + inherited policy and generation
POST  /api/nodes/{id}/mirror-plans        preview include/exclude/repair, recursion
POST  /api/mirror-plans/{id}/confirm      confirm current preview; return operation ID
GET   /api/operations/{id}                progress, blocked reason, result
POST  /api/operations/{id}/cancel         stop work; policy remains explicit
POST  /api/operations/{id}/retry          retry authorized current desired work
GET   /api/hosts                         account counts, health, capacity, backlog
POST  /api/accounts/{id}/reauth           M8 real provider flow; simulated in M6
POST  /api/accounts/{id}/drain-plans      safe preview, not immediate deletion
POST  /api/devices                       issue scoped mount credential once
DELETE /api/devices/{id}                 revoke, not delete audit history
```

Use `If-Match` or an explicit expected generation for state-changing plan
confirmation; reject stale plans. Server-side authorization is required even if
the UI disables a button. Bound pagination, traversal, job fan-out, and preview
cost. Return summaries without provider secrets.

Host and account management pages are generic over compiled plugins
([ADR 0012](decisions/0012-hoster-plugins.md) section 15):
- forms come from each plugin's configuration descriptor;
- each account shows its plugin id and version, layout, and precise
  availability reason;
- an account whose plugin is not in this build stays listed with its
  placements.

Mirror policies name hosts, never plugins. A missing plugin does not
change desired membership.

## 9. Acceptance cases

Test: empty nested dirs and restore; same tree in admin/mount; 5/8/13-account
placements; inherited exclusions and file exceptions; add a missing mirror;
repair only a missing shard; intentionally excluded hosts never auto-recreated;
blocked under-capacity host; overwrite during mirroring; move between policies;
concurrent remove-A/remove-B; account outage mid-removal; policy change between
preview and confirm; recursive changes with new children; restart after accepted
operation; canceled backfill; stale deletion job; returning offline account;
retained-version/reader pinning; and truthful directory aggregates.
