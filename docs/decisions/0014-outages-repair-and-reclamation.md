# ADR 0014 - Outages, repair, and reclamation

Status: **accepted (owner decisions 2026-12-23, issue #32); implemented
slice by slice in M6.** Implementation decisions within
`docs/failure-handling.md` and ADR 0012 sections 12 to 14.

## 1. Owner decisions (issue #32)

1. **Long outage:** an alert and an offered repair preview only. Nothing is
   repaired or declared lost on its own; an opt-in policy may come later.
2. **Outage threshold:** 24 hours, configurable.
3. **Garbage collection grace:** 7 days, configurable.
4. **Scrubbing:** a slow background scrub that covers everything about every
   30 days, configurable.

## 2. Account health (M6-1, migration 0013, `src/hosts/health.rs`)

**One guard.** `BackendSet::monitor` wraps every opened backend, so the
write and read paths, mirrors, removals, and backups are all covered without
code of their own. The guard gives each operation a deadline, learns from
its outcome, and refuses at once while the account is out.

**Dimensions** are independent columns of `account_health`: authentication
(valid, expired, blocked), reachability (healthy, suspect, rate limited,
unavailable), and full. Lifecycle and plugin availability stay where they
are. An account whose plugin is missing or disabled is never opened, so it
is never observed, probed, or backed off.

- `NotFound`, an integrity failure, and other answers about an object show
  that the account answers. They say nothing against it.
- Three failures in a row (`Unavailable`, I/O, an unknown outcome, or a
  passed deadline) make an account unavailable; one expired login, block, or
  rate limit takes it out at once.
- A full account still serves reads. Its quota is read again every 15
  minutes. Logging in does not clear it.

**Deadlines.** 30 s for a request, plus the size at 128 KiB/s for a
transfer. A dropped request ends as `BackendError::TimedOut`. For a put that
is an unknown outcome: G4 (settled absence) covers an answered
`UnknownOutcome` only, so `head` finding nothing does not prove absence.
The row stays `planned` and is cleaned up or completed later.

**Backoff.** From 5 s doubling to 15 minutes, shortened at random by up to
half. `Retry-After` is honored up to 7 days. An expired login is probed every
15 minutes, a blocked account only when the owner checks it. Data operations
never probe; `check` does. After a successful probe the failure count stays
until a transfer succeeds, so an account that only answers `check` backs off
longer each time.

**Whole host.** While all accounts of a host that are logged in are
unavailable (and it has at least two), one of them is probed for all. The
others wait with it, and are probed at once when it answers.

**State.** Changes are stored, so a restart forgets neither an outage nor
its backoff. The state in memory decides; a failed write is made up for at
the next change. A restore clears the table.

**Consequences.** Placement, protection counts, and the survivors of a
removal leave out accounts that are known to be out. Reads skip them
without waiting. `serve` runs the probes and, when an account is back,
resumes its cleanup and wakes the mirror worker. An outage queues no job.

**Limits.** A dropped delete can still take effect later. If the same slot
has been uploaded again by then, that object is lost; scrubbing (M6-4) finds
and repairs it.

**Answers.** A write that no host can take is refused as temporary (503 with
`Retry-After` over WebDAV) if the accounts that are out would be enough, and
as lack of space (507) otherwise.

## 3. Accounts while the daemon runs (M6-2, `BackendSet` in `src/storage/pool/mod.rs`)

This ends the restart-based activation of ADR 0012 section 12 (D5).

- **One registry.** `BackendSet` is a handle; the pool, the backups, and the
  admin pages share its slots. `get` returns the backend an account has now,
  and an operation keeps it to its end. Replacing a slot concerns later
  operations only, and never cancels or redirects a running one.
- **New accounts** are opened as soon as they are added, and get data after
  the owner's first check, as before.
- **Settings** change on the account's page. The account is opened with them
  first; only if that works are they stored and used. The location never
  changes. Limits that placement plans with change at the next check.
- **Accounts that failed to open** (a folder that was not mounted) are tried
  again every 15 minutes and by "Check account".
- **Health** belongs to the account and survives a replacement, but an
  account that was out is probed at once. Reports of the replaced backend no
  longer count: each slot has an instance number.
- **Still a restart:** another set of compiled plugins, and `--plugins`.

Opening an account must not disturb its earlier instance. Localdisk cleared
every staging file when it opened; now it leaves those of running puts. Its
usage counters are per instance, so puts that end on the old one are missing
from the new one's estimate until the next open; reservations are not affected.

## 4. Provider credentials (M6-3, `src/secrets.rs`, `backend/src/credential.rs`)

Implements ADR 0012 section 13 with a synthetic provider. No real login flow
exists before M8.

- **Descriptor.** A plugin declares at most one `FieldKind::Secret` field
  (`Field::secret`). Entered secrets travel apart from the other values: they
  are no settings, never come back in a form, and print as `Secret(..)`.
- **Storage.** `account_secrets` (migration 0014) holds AES-256-GCM
  ciphertext under an HKDF key of the data key (label "cloude_pool provider
  secret v1", salt pool id, key id). The account id and the generation are
  bound as AAD, and a trigger lets generations only rise. Nonces are random;
  a pool writes far too few credentials for a collision to matter. Without
  a data key no credential can be stored.
- **Handle.** `OpenRequest::credentials` gives a plugin `current()` and
  `replace(new, expected_generation)` of its own account; a stale generation
  is refused. An absent, damaged, or refused credential is an outcome of the
  operation. The account still opens, and logging in again repairs it.
- **Rotation.** A crash between the provider's rotation and `replace`, or an
  operation dropped there by its deadline, leaves a token the provider no
  longer takes: `AuthExpired`, then a login. If storing fails, the plugin may
  go on with the new token in memory; the host page says that a login is
  needed before a restart.
- **Logging in again** (`/admin/accounts/{id}/login`,
  `BackendSet::reauthenticate`). The credential is tried by a second instance
  that holds it in memory only. Where the plugin declares provider accounts,
  the one it reaches must be the confirmed one, or, if none is confirmed, no
  other account's. Then the credential, as rotated during the trial, and the
  identity are stored in one transaction, and the account gets a new backend.
  Any failure stores nothing and leaves the account as it was. The owner's
  write wins over a refresh that is under way.
- **`BackendError::IdentityMismatch`** is what a plugin returns when its
  credential reaches another provider account than
  `OpenRequest::provider_account`. It blocks the account until the owner acts.
- **Limit.** A plugin whose credential decides which provider account is
  reached must set `PluginInfo::provider_account`; without it the core has
  nothing to compare and only checks that the credential works.
- **Restore.** Checkpoints carry the encrypted rows. Tokens rotated since may
  be invalid, and then need a login.

## 5. Verification and repair of damage (M6-4, `src/storage/pool/scrub.rs`, `src/mirrors/scrub.rs`)

- **What.** Every stored shard of every committed version of a live file is
  read whole and must match its recorded MAC. The oldest check comes first;
  shards never verified come before all others. Checkpoints of the metadata
  are not covered.
- **Pace.** A pass takes three quarters of the interval (30 days, 1 to 365);
  the rest is slack. Each minute the daemon may read the share of all stored
  bytes that the elapsed time is of the pass, two shards at a time and at
  most 256 a step. Time beyond one hour is not saved up, so an outage or a
  pause causes no burst. Many new uploads can delay older shards, because they
  are checked first.
- **Evidence.** Only `NotFound` (G1) means missing, and only a whole object
  that fails its check means invalid. Any other error says nothing: the shard
  waits a quarter of a pass, so that one that keeps failing does not take the
  turns of the others. Accounts that are out are not asked.
- **Record.** `shard_objects` gains `verified_at_ms` and `damage`
  (migration 0015). A damaged shard keeps its row, but no longer counts for a
  complete copy, the protection shown, or the mirrors that must survive a
  removal. Reads try it last, and verify what they return in any case.
- **Repair.** Each damaged copy its file still wants gets one repair job. That
  job (ADR 0013 section 4) checks the whole copy, takes identical shards from
  another host or else rebuilds them, and is visibly blocked without a source
  or a destination. No repair is queued while the damaged shard's account is
  out, within 24 hours of the last one, or after the owner cancelled one at
  the same policy generation.
- **Not an exception to decision 1.** An outage leads to no repair: damage is
  recorded only by an account that answers.
- **Known limit.** A copy with an open but blocked job gets no repair until
  that job ends. The owner's repair replaces it at once.

## 6. Draining an account and declaring one lost (M6-5, `src/storage/pool/relocate.rs`, `src/mirrors/leaving.rs`, migration 0016)

- **Explicit only.** Both are owner actions behind the session fence. An
  outage of any length leads to neither (decision 1).
- **Drain.** The preview counts what moves, what does not (deleted files,
  excluded hosts, objects being deleted), and whether backups are stored
  there. The start is refused unless every shard has another account that
  holds no other index of its stripe, and all of them have room together. The
  account is then `draining`: it is read, but gets no new data. A drain can be
  paused, resumed, and ended (the account becomes active again). An emptied
  account stays `draining`; removing accounts is not part of M6.
- **Declared lost.** The preview lists the versions of live files that no
  combination of the other accounts can give back; the confirmation is refused
  if that list changed. The account is closed and not asked again, nothing on
  it counts (`damage = 'lost'`), and its shards are stored again elsewhere.
- **Move.** A third kind of owner-caused job, `move`, one per version and
  host. Each shard is read from its account if possible, else from another
  host or rebuilt. It is stored on the new account, read back whole, and
  verified. One transaction then stores the new row and marks the old one as
  retiring, so exactly one counts at every moment. The old object is deleted
  after the reads that may use it. During the overlap a slot has two rows;
  only a running move may plan the second (trigger in 0016).
- **No destination.** The job stays blocked with the reason and is tried again
  every 15 minutes. Two indexes of a stripe never share an account.
- **Return.** A lost account can be taken back. What is still recorded there
  can be read at once, since every read verifies, but counts as protection
  only after a repair or the background verification has checked it. What was
  replaced, deleted, or excluded meanwhile does not come back; its objects are
  reclaimed (section 7).
- **Consequences.** Moves may use the repair headroom. A host with a draining
  or lost account is no surviving mirror for the removal of another one until
  its copies have moved. Backups on the account are not moved.

## 7. Reclaiming space (M6-6, `src/storage/pool/reclaim.rs`, `src/mirrors/reclaim.rs`, migration 0017)

- **What.** The objects of deleted files, after a grace period (7 days, 1 to
  365) counted from the deletion; objects whose delete was begun but never
  confirmed (a drain that ended early, an account that returned); uploads that
  were stopped and that no open job goes on with, for example because the host
  is no target any more (added in M7-1); and orphans.
  Older versions of a file that still exists are history and stay.
- **Queue.** The shard rows are the queue. One transaction checks the tombstone
  and its age again and marks the rows `retiring`; the database allows that
  without a job only for a deleted file. Then running reads of the version are
  waited for, and the objects are deleted. Only a confirmed delete, or
  `NotFound` (G1), makes a row `absent`. A stop at any point resumes from the
  rows. Objects on an account that is out stay queued and hold up no others.
- **No overlap with jobs.** A step never runs while mirror jobs do: a job could
  store a shard again under the name being deleted.
- **Orphans.** Each account is listed once a day. An orphan has exactly a shard
  name of this pool (its id is part of the name) and no row. It is recorded
  when first found and deleted after its own grace period, if no row names it
  even then. What a listing lacks proves nothing and is not used. Nothing else
  on an account is touched; parts of old checkpoints are not swept.
- **After a restore** nothing is reclaimed until the owner allows it, also not
  the uploads of a write that was running when the backup was made: the
  restored metadata may be older than the objects. Orphans are recorded only
  from then on, so their grace starts with the approval. A later restore holds
  everything again. Files deleted after the backup appear again in the
  restored tree; they are readable only while their objects still exist.
- **Limits.** The figures of one step: 200 copies, 1000 orphans, one account
  listed.

## 8. Incidents, audit log, and pages (M6-7, `src/mirrors/incidents.rs`, `src/audit.rs`, `src/http/upkeep.rs`, migration 0018)

- **Incidents** are derived from what health knows, and from accounts that did
  not open, after every probe round (at most a minute apart). One is open per
  account, or one for the whole host while all its accounts (more than one)
  are out. Accounts that go out shortly before, or come back shortly after (15
  minutes), are part of the host's. An outage within an hour of the last one
  continues its incident and counts as another occurrence. Ended incidents are
  kept for 90 days. A full account is no outage; it shows on the status page.
- **A long outage** (24 hours, 1 to 720) becomes an alert once: a line in the
  server's output, a notice on the overview, and links to the repair preview
  and, for a single account, the declare-lost preview. Nothing else reads
  incidents: no repair, move, or loss follows from one (owner decision 1).
- **Audit log.** Triggers write an entry in the transaction of the change:
  owner, sessions, devices, hosts, accounts and their lifecycle, drains,
  settings, restores. Policy changes, removals, repairs, and replaced
  credentials are recorded by the code that makes them. Entries name columns
  one by one and hold no password, token, verifier, credential, or value of an
  account's settings; labels and paths are the owner's own. Entries never
  change; the latest 10,000 are kept.
- **Limits.** Failed logins are not recorded (they are rate limited), nor which
  session made a change: there is one owner. The log is in the metadata, so a
  restore returns it to the backup's state and adds the restore. Changes to the
  backup settings and job retries are not recorded. No notification leaves the
  server.
- **Pages** (owner session only): `/admin/status`, `/admin/audit`,
  `/admin/settings` with the approval after a restore, and per account the
  previews and actions for draining, declaring lost, and taking back. Logging
  in again exists since M6-3. An emptied account stays; removing it from the
  pool is not part of M6.
