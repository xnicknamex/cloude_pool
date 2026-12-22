# ADR 0013 - Mirror policy and reconciliation jobs

Status: **accepted (owner decisions 2026-12-21, issue #21); M5-1 to
M5-4 implemented.** Implementation decisions within
`docs/namespace-and-mirrors.md` sections 2-7, ADR 0006 (placement), and
ADR 0007 (write path). Slices: M5-1 policy model (#22), M5-2 jobs (#23),
M5-3 admin actions (#24), M5-4 pages (#25).

## 1. Owner decisions (issue #21)

1. **Explicit rows.** One row per explicit choice
   `(node, host, include | exclude)`; no row means inherit. The root's
   includes are the pool's default targets. One pool-wide policy
   generation.
2. **`min_complete_mirrors` = 2.** A removal retires the copies of a
   host only while at least two other complete mirrors of every affected
   retained version survive. With two hosts, removing one is refused.
   Writes are unchanged: one complete host acknowledges (ADR 0007).
3. **New hosts: always offered.** Creating a host offers a root include
   with a backfill preview; nothing is copied before the owner confirms.
   Manual "Start mirroring" of one file or directory to a host is M5-3.
4. **Jobs: configurable now.** Durable job rows with idempotency keys;
   the number of files mirrored at once is a setting (1-16, default 2).

## 2. Policy model (M5-1, migration 0010, `src/namespace/policy.rs`)

- `mirror_choices (node_id, host_id, choice)`, primary key
  `(node_id, host_id)`. Choices stay attached to stable node ids, so a
  move keeps them; a deleted node keeps its last choices for work that
  still names it.
- Effective targets: the choices of the node's ancestors applied from
  the root down, then its own (one recursive query). A new child
  therefore follows its parent's current choices, now and later.
- At the root, where nothing is inherited, an exclude is stored as no
  choice.
- Every change (`Namespace::set_mirror_choice`, a new host) raises
  `mirror_settings.generation` in the same transaction; the setter checks
  the session fence like every namespace change.
- `mirror_settings` also holds `min_complete_mirrors` (2) and `workers`
  (2) for M5-2/M5-3.
- Policies name hosts, never plugins: a host whose accounts lack their
  plugin keeps its targets (`tests/availability.rs`).

**Writes.** A new version goes to the effective targets of its path
(`Namespace::write_targets`): an existing file's own, or for a new name
its parent's. COPY uses the destination parent's targets, since the copy
is a new node. With no target the write is refused (`NoMirrorTarget`,
WebDAV 507) before anything is staged. A policy change after the targets
were read is reconciled by the jobs of M5-2, not by the write.

**Moves.** Metadata only: the node keeps its own choices and inherits the
rest from the new parent. A move that would take away the node's last
target is refused in the move's transaction (`NoMirrorTarget`, 507); a
pool without hosts still moves freely. Copies on hosts the node no longer
targets stay until M5-2/M5-3 reconcile them.

**Upgrade.** Before migration 0010 every version went to every host. The
migration makes every existing host an explicit root include, so
existing pools keep that behavior. Until M5-4 `Registry::create_host`
added a new host as a root include; now it only creates the host (section
5, decision 3).

**Not in M5-1.** No backfill or removal of copies, no blocked reasons, no
policy pages. The file page still lists every host and shows an
intentionally excluded host as "no copy"; M5-4 separates desired and
actual copies there.

## 3. Mirror jobs (M5-2, migration 0011, `src/mirrors.rs`, `src/storage/pool/mirror.rs`)

**Change to ADR 0007 (owner approval 2026-12-21).** ADR 0007 let only a
staged version gain shard rows and `stored` copies, and kept one row per
(version, host, stripe, index). Mirroring needs both changed:
- `shard_objects` gains `attempt` (0 for the version's write, n > 0 for
  the nth mirror attempt on that host) and is rebuilt like 0008 (no
  transaction, safe to run twice, foreign-key guard). Partial unique
  indexes allow at most one row per slot, and one per (account, object
  name), that is not `absent`, so a slot whose attempt ended `absent` can
  be planned again.
- A committed version gains `planned` rows, and `stored` changes, only
  for a host and attempt that a `running` row of `mirror_jobs` names.
  Capacity reservations for a committed version need the same job.
- Unchanged: rows are never deleted, states only move forward, and a
  commit still needs one complete host.

**Data path (`Pool::mirror`).** Encoding is deterministic (frame-index
nonces), so a mirror decodes the version through the verified read path
and encodes each stripe again. Every new shard's MAC must equal the MAC
recorded for its slot on every other host before it is uploaded;
otherwise the run is blocked ("encodes differently") and uploads nothing.
This needs k downloads per stripe. Since M5-3, identical verified shards
are copied from other hosts instead when at most k are missing (section 4).

**Each run** (as of M5-2; section 4 changes steps 1 to 3)**:**
1. Deletes objects that earlier mirror attempts left on the host while it
   is not complete (rows `absent` once deleted; what cannot be deleted
   blocks the run).
2. In one transaction: checks the claim, the version (committed, file
   not deleted), and that the host is still one of the file's targets;
   a complete host ends here; a host holding a partial copy from the
   version's own write is blocked ("repair it first", M5-3); otherwise
   it reserves the host (`reserve_mirror_in`, the write headroom kept)
   and plans every slot with the claim's attempt.
3. Per stripe: encode, compare MACs, upload, then in one transaction
   check the claim and policy again and record the outcomes. The last
   stripe's transaction adds the host's new shards to observed usage and
   ends its reservations.
4. A run that does not complete deletes what it uploaded.

**Jobs (`Mirrors`).**
- States: queued, running, blocked, done, cancelled; one open job per
  version and host (a partial unique index), so repeated scans and
  requests converge on one job.
- The reconciler queues a job for every committed version (current and
  older retained ones) of a live file with content whose targets include
  a host without a complete copy, in transactions of 500 versions without
  I/O. It cancels open jobs whose file was deleted or whose host is no
  longer a target. A full scan per pass is a marked shortcut.
- A claim raises the job's attempt above every attempt on that version
  and host. The worker runs the claimable jobs, `workers` at once (the
  setting, 1-16, default 2); each runs once per step.
- Outcomes: complete is done; blocked is retried after 15 minutes; a
  stale run (claim lost, file deleted, host excluded) is cancelled with
  the reason. A job the owner cancelled stays cancelled.
- Cancelling stops new work only; a running job stops at its next
  stripe and deletes its upload. A cancelled job is not queued again
  until the policy generation changes or the owner retries it.
- `Mirrors::open` puts jobs a previous run left running back in the
  queue; their attempt is deleted when they next run. Staging is cleared
  at every start.
- `serve` runs the worker beside the backup daemon: a step at start, then
  every minute or when nudged.

**Not in M5-2.** No job pages (M5-4), no nudge from writes or from
`Namespace::set_mirror_choice` yet (the minute tick finds them).

## 4. Owner actions (M5-3, migration 0012, `src/mirrors/actions.rs`, `src/storage/pool/{mirror,retire,pins}.rs`)

**Schema.** `mirror_jobs.kind` is `copy` (the reconciler's), `repair`, or
`remove`; still one open job per version and host, across kinds.
`shard_objects.retiring` is set just before an object's delete is first
sent and never goes back. A shard being retired counts for nothing:
not for completeness, protection, or a survivor. Triggers: only a running
repair or removal sets it, and a removal never adds shards.

**Filling gaps (changes section 3).** A run uploads only the slots the host
lacks, so a partial copy (a failed write, an interrupted run, a stopped
removal) is completed, not blocked. Before that it deletes objects of
unknown outcome and those being retired. An interrupted run's stored shards
are kept; a run that ends without completing still deletes its own. Filling
gaps may use the repair headroom; a whole new copy may not. Stored shards
become observed usage with their stripe, and a confirmed delete takes them
off again.

**Preview and confirm.** `Mirrors::preview` and `Mirrors::confirm`, for
*start* and *remove* (since M5-4 both are one `MirrorChange`, section 5).
The preview's token covers the action, node id, host,
policy generation, and for a removal every version that would lose its
copy. `confirm` checks the actor's fence, computes the plan again in the
transaction that changes the policy, and refuses if the token differs.
Overrides below the entry stay and are counted as exceptions.
- *Start*: the entry targets the host afterwards. The reconciler queues
  the copies.
- *Remove*: it does not. This queues one removal job per
  version, current and retained, in the same transaction. It is refused if
  any version would keep fewer than `min_complete_mirrors` survivors, or
  if the entry would have no target.

**Survivors** of a version are hosts that are targets of its file, hold
every shard on record, none of it being retired, on active accounts opened
in this run, and have no unfinished repair. Since a removal excludes its
host when it is confirmed, the second of two competing removals sees the
first.

**Removal run (`Pool::retire`).** Checks the survivors, waits (60 s at most)
for reads of the version that began before that check, and looks up every
shard of the survivors (`head`: existence and length). Then per stripe: the
lookup again, one transaction that checks the claim, the policy, and the
floor again and marks the stripe's shards, then the deletes. A survivor's
outage stops it at that stripe. Objects that cannot be deleted stay
recorded and the job is blocked as "excluded; cleanup pending", retried
every 15 minutes. Targeting the host again, or deleting the file, cancels
the job. The survivors' content is not read again: their MACs were checked
when they were stored, and scrubbing is M6.

**Repair (`Mirrors::repair`, `Pool::repair`).** Downloads and verifies every
recorded shard of the host. One that is `NotFound` is recorded absent; an
invalid one is deleted only after its replacement was built and verified.
An unavailable account is neither: the job ends done with "N shards could
not be checked". After the check the job becomes a copy job, so a retry
does not download everything again.

**Cancel and retry** work for every kind. A cancelled removal keeps what it
has not deleted and the host stays excluded. No scan queues removals.

**Limits.**
- A write that chose its hosts before a removal was confirmed can commit a
  copy to the excluded host afterwards, and a move can bring one in. It was
  not in the preview, so it stays until the owner removes the host again.
- Preview and confirm walk the subtree in one transaction (a marked
  shortcut).
- `confirm` and `repair` check the actor's fence, not that it is a browser
  session: the pages of M5-4 must accept sessions only.

## 5. Pages (M5-4, `src/http/mirrors.rs`, `src/mirrors/status.rs`)

**One change type.** `MirrorChange` is the entry's own choice for one host
(inherit, include, exclude) plus `replace_below`: also remove the own
choices for that host of every live entry below, so that all of it follows.
Without it they stay and are counted. Whether a change starts or removes
follows from the result: the entry targets the host afterwards or it does
not. The token also covers the choice and `replace_below`.

**Routes**, all behind the owner-session guard; a request with a device
credential is refused, also together with a session:
- `GET /admin/mirrors/preview` and `/admin/mirrors/repair` show what would
  happen and change nothing; the forms on them post to
  `/admin/mirrors/confirm` (with the preview's token) and
  `/admin/mirrors/repair`, with the CSRF token. A repair needs no preview
  token: it replaces only missing and invalid shards.
- `GET /admin/mirrors` lists jobs, 50 per page, by state, with progress,
  reason, and next try; `POST .../jobs/{id}/{cancel|retry}` and
  `.../workers`. These have no preview of their own: they stop or resume a
  job that is shown, whose policy change was confirmed before.

**New hosts (decision 3).** `create_host` changes no policy. The host's
page offers mirroring the whole pool to it, through the same preview, for
as long as the root does not target it. This holds for a pool's first host
too: until its offer is confirmed, writes are refused with 507. The
`add-local-account` command says so when it creates a host.

**Desired and actual.** A file's page shows per host whether it is a target,
its own choice, the copy, and open jobs of all its versions. A host that is
no target is "not a target", "excluded; cleanup pending", or "a copy is
still here". A folder's page totals the current versions of the whole
subtree per host: complete, complete but partly on unavailable accounts,
partial, without a copy, and copies left on hosts that are no target.

**Bounds.** A subtree of more than 5,000 entries or 50,000 shards is not
totalled, and the page says so. A preview names at most 20 unsafe versions
and counts the rest.

**Limits.**
- Removing a host is refused if the entry itself would have no target. An
  entry below that excludes the remaining hosts is not checked: if it holds
  no file content, new writes there are refused until it gets a target.
- Preview, confirm, and repair still walk the subtree in one transaction
  (section 4); the browser routes' 30 s limit then ends a too large one
  without a change.
