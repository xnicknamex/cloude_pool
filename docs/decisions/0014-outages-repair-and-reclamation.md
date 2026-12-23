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
