# Verification record

## M7-7: access, secrets, dependencies, and the operating guide (2026-12-23)

Issue #48.

- **Every route, method, and credential** (`only_an_owner_session_opens_an_administration_route`,
  `tests/http.rs`). The routes are read from the router's source, so a new one is checked
  without being listed. With no credential, an ended session, a read-only, read-write, or
  revoked device, or the owner's password as a device password, no administration route
  opens with any of 7 methods, nor with a device next to a valid session. A session
  without its token changes nothing. `/dav` had its own tests already (M2-2, M3-3).
- **Secrets** (`the_log_the_state_and_the_backups_contain_no_secrets`, `tests/http_tls.rs`). After
  sign-ins, devices, refusals, a backup, and a password reset with the real program, 12
  secrets are searched in the log and in every file of the state directory (metadata
  with the audit log) and the backup: passwords, session and form tokens, app passwords
  and their Basic form, the recovery key. None is found. Provider credentials: M6-3.
- **Planted faults:** 5 of 5 caught: a route outside the owner's guard, a device let through it,
  form tokens not checked, an app password in the audit log, and the old referrer policy.
- **Dependencies:** `cargo deny` (advisories, licenses, sources) and `cargo audit` (258 crates in
  the lockfile, 1,689 advisories) report nothing. All crates come from crates.io. Native code: SQLite 3.54.1
  (bundled by libsqlite3-sys 0.40.0) and AWS-LC (aws-lc-sys 0.47.0). `ring` is in the
  lockfile only and is not built. The project's own code forbids `unsafe`.
- **Operating guide** (`docs/operating.md`): supported systems, and an action for each failure.
- **Gate (Linux):** 565 passed, 0 failed, 43 ignored; fmt, clippy, SDK clippy, and deny
  pass. A run before it, with a Windows build and mounts on the same machine, failed one
  test: `live_locks_are_bounded_and_expired_ones_do_not_count` has a time limit and needed
  68 s. It then passed 5 of 5 on its own, and in the gate.
- **Gate (Windows 11, natively, full suite):** 563 passed, 0 failed, 14 ignored.

## M7-6: mounts through failures, and the pages in a browser (2026-12-23, Linux and Windows)

Issue #47.

**Sign-in did not work in a browser; found and fixed.** The server sent
`Referrer-Policy: no-referrer`. Chrome 158 and Firefox 162 then send `Origin: null` with a
form, and the origin check refuses that, so every form of the administration answered
403. It has been so since M2-2. The HTTP tests set `Origin` themselves and passed, and the
pages had only been looked at as rendered files. Now `same-origin`; the origin check is unchanged.

**Mounts** (`tests/mount_upkeep.rs`, rclone 1.76.0, needs `CLOUDE_POOL_RCLONE`). Server and
rclone run on the system the test is built for, so on Windows this is the first mount
against a server running on Windows:
- folders, a 20 MB file, saving through a rename, deleting, a server restart, and a read in
  the middle of a file that no cache holds;
- a whole host out: reading and writing go on. Both hosts out: a read fails with an error,
  the files stay listed, and nothing wrong is read;
- an account drained while files are read and written, and another one whose folder is
  gone declared lost: every file is still read, also from the repaired host alone.

Both tests pass on Linux (51 s) and natively on Windows 11 with WinFsp (63 s).

**Pages in Chrome 158** (headless, driven by hand-written steps; a server binary with two hosts of six
folders). Every page was opened at 1200 px, and at 390 px with the dark scheme, and every form
used except those listed below:
- sign in and out, wrong password, devices, sessions, folders, rename, move, delete, a
  delete from an outdated page (409), a download, hosts, accounts, account settings, mirror
  offers, previews, removal, repair, drain with pause and stop, loss and return, backup, settings, workers;
- each page has a title, a language, one main heading, labels on its fields, and is not wider
  than the window; the browser reports no blocked style or script.
- Fixed: the overview had no main heading; tables broke words and buttons in two ("Revok-e").
- Not used in the browser: provider login (needs a plugin that has one), resuming a drain, job
  retry and cancel, and allowing deletions after a restore. The router tests use them.
  Firefox: only the `Origin` it sends.

**#16, rclone hanging after an unmount:** tested again with 13 parallel full runs on Linux (208
tests): one run hung, with two mounts at the same moment. The cause is now confirmed: Ubuntu's
`wsl-pro-service` started meanwhile in its own mount namespace and kept a copy of both
mounts, so the kernel did not end them. It is neither the server nor rclone, and what the
server stored was not affected. It stays a known limit of this WSL machine.

## M7-5: plugins from outside the repository (2026-12-23, Linux and Windows)

Issue #46, ADR 0012 sections 9 and 19. `tests/composition.rs` builds real deployments
with Cargo from the templates in `tests/composition/`:

- **Two sources, one server:** a plugin used by path and one from a `file://` git
  repository, both written against the SDK alone. The lockfile names the exact commit
  and holds one SDK. The plugin's own project passes the SDK's contract suite.
- **Reproducible:** another checkout with the same lockfile builds with `--locked`, and
  the lockfile stays the same.
- **Leaving and returning:** with a file on five accounts of each plugin, a server built
  without one plugin reports its accounts as not in this build. After a round of mirror
  jobs, verification, and reclaiming, every account, object count, and job is as before,
  and the file is read from the other host. With the plugin back, its accounts alone
  serve the file.
- **Refused:** two plugins with one id (the server does not start and leaves the state
  directory empty), a plugin for SDK 9.0 (Cargo names the versions), and a plugin with the
  SDK from another repository (does not compile).
- **Sources:** `cargo deny` accepts the plugin's repository only while the deployment's
  list names it.
- **The core is unchanged:** every file of it is the same before and after.
- **Runs:** Linux passes (17 to 56 s), Windows 11 natively too (189 s). CI runs it on both systems, and the
  `cargo deny` part on Linux.

## M7-4: logs, health, metrics, and packages (2026-12-23, Linux and Windows)

Issue #45.

- **Log:** every event of `serve` is one line, `time= level= area= msg=`, on standard
  output (errors too, which went to standard error before). The message is quoted and
  escaped, so a file name with a line break cannot fake an event (unit test).
  `tests/log_sites.rs` still allows only one place that writes, and
  `tests/http_tls.rs` still searches the whole output for every secret it used. The
  start lines (certificate, address) and `stopped` stay plain text.
- **`/healthz`:** `ok` without a login, nothing else. **`/admin/metrics`:** only for the
  owner's session; a device credential gets 403 (`tests/http.rs`). Its figures are
  compared with the database (`tests/mirror_pages.rs`).
- **Package (Linux):** `packaging/package.sh` makes the archive and its checksum, which
  verifies. It holds the license texts of the dependencies (`THIRD-PARTY-NOTICES.txt`);
  five of 256 crates ship none and are named with their license. The packed program ran under the sandbox settings of
  `packaging/cloude_pool.service` in a user's systemd instance (with `ProtectHome=read-only`
  instead of `true`, since it lay in a home folder): it started, answered `/healthz`, and
  stopped in order. `systemd-analyze security` rates the unit 3.5 (OK).
- **Not run:** the unit as a system service with its own user, the Windows archive and
  the "Package" workflow (first run with the pull request), and the Task Scheduler setup in
  `docs/operating.md`, which says so.
- **Gate (Linux):** 565 passed, 0 failed, 39 ignored; fmt, clippy, SDK clippy, and deny
  pass. **Windows, natively:** the library tests, `http`,
  `http_tls`, `plugin_startup`, `mirror_pages`, and `log_sites` pass; the rest was not run
  again there.

## M7-3: load and scale (2026-12-23, Linux and Windows)

Issue #44. Migration 0019 (an index), schema version 19.
Machine: Intel Core Ultra 7 155H, 11 threads and 15 GB for WSL2, local SSD,
release build, localdisk accounts. **Local folders have no network latency; the
throughput figures say nothing about a real provider.**

**Scale** (`cargo test --locked --release --test scale -- --ignored --nocapture`):
100,000 files, 1 TB, 974,895 shards, simulated by metadata (255 MB) on hosts of 5, 8,
and 13 accounts. "Others" is the longest another small change waited.

| Operation | Before: time / others | Now: time / others |
|---|---|---|
| Worker pass with nothing to do | 10.0 s / 60 ms | 1.1 s / 6 ms |
| Preview: remove a host from 10,000 files | 30 s | 0.2 s |
| Confirm it | made other changes fail | 0.3 s / 0.3 s |
| Preview: remove a host from every file | 23.8 s | 1.7 s |
| Confirm it | 28.6 s / 28.6 s | 3.4 s / 3.4 s |
| Take it back | 7.3 s / 7.3 s | 0.7 s / 0.7 s |
| Pass that cancels those jobs | 22 s / 12.2 s | 3.4 s / 50 ms |
| Preview of a drain, starting it | 5.9 s, 5.8 s / 5.8 s | 0.3 s, 0.3 s / 0.3 s |
| Pass that queues its moves | made other changes fail | 3.9 s / 72 ms |
| Preview of a loss, declaring it | not reached | 0.4 s, 0.7 s / 0.7 s |

Also: restart 0.2 s, folder page of 100 files 36 ms, placement of a 100 GB file
38 ms, deleting a folder of 10,000 files 61 ms.
- **Targets set for this slice:** the write lock held for at most about 2 s, an idle
  pass under 1 s, previews far below the browser's 30 s. **Two are missed
  slightly:** confirming a removal for every file at once (3.4 s) and the idle pass
  (1.1 s, only reads). Both stay as `shortcut:` comments.

**Load** (`cargo test --locked --release --test load -- --ignored --nocapture
--test-threads 1`), peak memory of the process and of the staging folder:

| Work | Speed | Memory | Staging |
|---|---|---|---|
| Write 3 GB, one host | 225 MB/s | 41 MB | 167 MB |
| Read it | 742 MB/s | 198 MB | 0 |
| Write 1 GB, three hosts | 113 MB/s | 194 MB | 167 MB |
| Write 8 files of 100 MB at once, three hosts | 71 MB/s | 203 MB | 1,333 MB |
| 16 readers at once | 908 MB/s | 255 MB | 0 |
| 2,000 small files, 8 at once, three hosts | 45 files/s | 213 MB | under 1 MB |
| 200 MB with one account 500 ms late: write, read | 59, 153 MB/s | 227 MB | 167 MB |

- 64 KiB from a random place: median 1.4 ms, 99 of 100 within 2.8 ms.
- Staging is about 167 MB per running upload, whatever its size.
- `serve` on a new pool listens after 17 to 51 ms and stops 5 ms after SIGTERM when
  idle. With open connections it waits at most 10 s (`drain_timeout`).
- **Full disk** (Linux, a 200 MB tmpfs as state directory): an upload that cannot
  be staged is refused and leaves nothing, a change without room for the metadata
  is refused, committed files stay readable, and with room again writes work.

**Found and fixed:**
- A read waited for a late account in every 1 MiB window, although spare shards
  were elsewhere. Reading 200 MB did not end within the 40 s left to it; now 1.3 s.
- A disk that ran full while staging was answered 500 instead of 507.

**Checks:** Linux 562 tests pass (one, new in this slice, was wrong in the gate run
and passes since it was corrected; the whole gate ran before that), fmt, clippy, SDK
clippy, deny. Mixed run: 36 new seeds (200 to 235, 300 steps) pass, the last 12 with
the final code. **Windows, natively:** the library
tests and the 11 affected files (`pool`, `dav`, `mirror_*`, `leaving`, `scrub`, `soak`,
`job_crash`, `migration_0008`, `persistence`) pass; the rest was not run again there.
**Planted faults:** 15. 12 are caught, four of them only after new tests, one after
its test was sharpened. Three change nothing that can be seen, because a second
check decides.
**Not covered:** a full disk on Windows, provider latency (M8).

## M7-2: process kills and recovery (2026-12-23, Linux and Windows)

Issue #43. Tests only; no server code changed.

- **Kills (`tests/job_crash.rs`):** a child process aborts right before and right
  after its Nth provider call, for every N until the work ends by itself: a write
  with its commit (12 calls), backfill (10), repair (18), move (8), removal (24),
  reclaim (13). Right after each kill the file reads back exactly, the copies
  that must survive are whole, and every shard that counts exists. Then the work
  finishes with no stray object, planned shard, or reserved space.
- **Restore without a plugin (`tests/availability.rs`):** into an empty state
  directory, by a build that lacks the plugin of five accounts. They are
  unavailable with a reason; three rounds of jobs, verification, and reclaiming
  delete, repair, and mark nothing. With the plugin back everything reads.
- **Mutants:** 4 of 4 killed, one only after the check that counted shards exist
  was added.
- **Windows, natively:** both files pass.
- **Limit:** the processes are killed, not the machine. What a power cut does to
  data the system had not yet written is up to SQLite's and localdisk's syncs.

## M7-1: scenario matrix and a mixed run (2026-12-23, Linux and Windows)

Issue #42. `docs/failure-handling.md` section 7 now names the test for each row.

- **Gate (Linux):** 552 passed, 0 failed, 34 ignored; fmt, clippy (workspace and
  SDK alone, `-D warnings`), and `cargo deny` pass. **Windows, natively:** the new
  and changed files (`soak`, `scenarios`, `reclaim`, `backup`) pass; the rest was
  not run again there.
- **Mixed run (`tests/soak.rs`):** hosts of 6, 8, and 13 accounts; many kinds and
  outcomes of steps drawn from a seed, jobs stopped midway, changes beside running
  jobs. At the end each mirror alone serves every file and nothing is left over.
  Seeds 1 to 24 (two failed: the defect below, and a wrong check in the test) and,
  with both corrected, 15, 21, and 25 to 70 with 300 steps, and seeds 101 to
  105 with 2,500 steps. All pass now. The normal suite runs seed 1 with 250 steps.
- **Found by it, fixed:** a copy that was killed midway and whose host was then
  excluded left its planned shards, their objects, and their reserved space
  behind for as long as the file existed. ADR 0014 listed this as a limit; the
  space on the account was never given back. Reclaiming now deletes them
  (`tests/reclaim.rs`; the test fails without the change).
- **New tests for rows without one:** staging that takes nothing, three accounts
  of one host out, a rename or delete during a repair, the mirror policy after
  a restore.
- **Not covered here:** a really full disk (M7-3; here the staging folder is
  missing), and real providers.

## M6: Windows, rclone mounts, and audit (2026-12-23)

- **Native Windows 11, from the WSL checkout** (`cargo test --locked
  --workspace --all-targets --no-fail-fast --target x86_64-pc-windows-msvc`):
  544 passed, 1 failed, 4 ignored, plus the 9 `plugin_startup` cases. The
  failure was in a test of M6-3, not in the server:
  `credentials_are_encrypted_and_bound_to_account_and_generation` read the
  locked state file, which Windows refuses, and behind that used `/nowhere`,
  which is no absolute path there. Both corrected; `tests/secrets.rs` then
  passed 3 of 3 runs on Windows, and on Linux. The other files were not run
  again there after this test-only change.
- **rclone v1.76.0:** 16 of 16 Linux cases (58 s), and 13 of 13 Windows cases
  with WinFsp against the server in WSL2 (275 s, one at a time).
- **`cargo audit`:** no advisory for the 258 dependencies.
- **CI:** see draft PR #40.
- **Not tested:** a mount against a server running on Windows; the new pages in
  a browser.

## The rare failure of the dropped-upload test (2026-12-23, Linux)

`on_the_wire_a_client_gone_during_an_upload_or_copy_leaves_nothing_behind`
failed about once in several hundred runs under load, also on `main`. The test
was at fault; no cleanup is lost and no server code changed.

- **Cause:** while the server stores a stripe, the handler asks for no more of
  the body, and hyper then does not read the connection (`poll_read_body` in its
  `h1/dispatch.rs` is not reached). A client that goes away after the first
  stripe has arrived, but before the second is read, is noticed only when the
  transfers of the first end. In the test they waited on a fake clock that
  never moved. Usually the client was gone before the first stripe was complete.
- **Proof:** with the disconnect placed after the first stripe, the old test
  setup hung 6 of 6 times in the reported state.
- **Change:** the test covers that case on purpose and lets the clock move for
  uploads. A copy is still cleaned up with the clock stopped. 800 of 800 runs
  passed, 32 at once.
- **In service:** the cleanup of such an upload is delayed until the running
  transfers end or hit their deadline (30 s plus the length at 128 KiB/s for
  each request). ADR 0011 now says so.

## M6-7: incidents, audit log, and pages (2026-12-23, Linux)

Issue #39, ADR 0014 section 8; migration 0018. Local folders and synthetic
data only. This completes the slices of M6; the gate #27 is the owner's.

- **Gate:** 547 passed, 0 failed, 33 ignored; fmt, clippy (workspace and SDK
  alone, `-D warnings`), and `cargo deny` pass.
- **A failure in the run before that one, not from M6:**
  `tests/dav.rs` `on_the_wire_a_client_gone_during_an_upload_or_copy_leaves_nothing_behind`
  failed once: 20 s after the client was gone the upload was still `staged`,
  with 5 reservations and 3 staging files. Repeated 500 times each on this tree
  and on `main` (`ff5d525`), up to 32 at once: 0 failures here, 1 on `main`
  with the same state. Cause found afterwards, see the entry above.
- **Issue gate (`tests/incidents.rs`, `tests/mirror_pages.rs`, `tests/http.rs`):**
  - *One incident for a host:* also when its accounts go out, or come back, one
    after the other.
  - *Nothing automatic:* after 31 days out there is one alert and no job, no
    drain, no loss, and no changed shard.
  - *No credentials in the audit log:* passwords, the session token, the app
    password, hashes, provider credentials, and account folders are looked for
    and absent.
  - *Device credentials* get 403 on every new page and action, also together
    with a valid session.
- **Run by hand:** `serve` on loopback with throwaway local accounts, pages
  read with curl. A host whose folders were moved away showed one outage. The
  first run also showed a mistake the tests had missed: accounts that came back
  one by one each left an incident of their own. Corrected (15 minutes for a
  host to return), tested, and seen right in a second run.
- **Mutants:** 21 written. Of the first 18, 17 were killed; the survivor (a host
  with a single account) got a test. After the correction the 12 on incidents
  ran again with 3 new ones: 15 of 15 killed.
- **Not tested:** Windows, CI, `cargo audit`, the mount tests, the pages in a
  browser.

## M6-6: reclaiming space (2026-12-23, Linux)

Issue #38, ADR 0014 section 7; migration 0017. Local folders and synthetic
data only.

- **Gate:** 536 passed, 0 failed, 33 ignored; fmt, clippy (workspace and SDK
  alone, `-D warnings`), and `cargo deny` pass. This run also covers the final
  M6-5 code. Afterwards only the orphan test was extended; `tests/reclaim.rs`
  (8 tests) was run again and passes.
- **Issue gate (`tests/reclaim.rs`):**
  - *Not before the grace period, nor under a reader:* the objects stay until 7
    days after the deletion, and until a running read of the file has ended.
  - *A stop in the middle* resumes from the shard rows after a restart; an
    account that is out keeps its objects queued.
  - *A partial listing proves nothing:* hidden objects change no row.
  - *After a restore* nothing is deleted, also no abandoned upload, until the
    owner allows it; the next restore holds it again.
  - *Unrelated objects stay:* another pool's shards, a name with a suffix, and
    a stranger's file.
- **Mutants:** 14 written, 13 killed at first; the survivor (an orphan was
  forgotten when its delete failed) is killed by the extended test. 14 of 14.
- **Corrected on the way:** the restore test planted its orphan next to a file
  picked at random and failed now and then; it now picks a fixed one.
- **Not tested:** Windows, CI, `cargo audit`, the mount tests, a process kill
  (stops are cancelled futures plus a reopened store), a large backlog.

## M6-5: draining accounts and declaring them lost (2026-12-23, Linux)

Issue #37, ADR 0014 section 6; migration 0016. Local folders and synthetic
data only.

- **Gate:** 525 passed, 0 failed, 33 ignored; fmt, clippy (workspace and SDK
  alone, `-D warnings`), and `cargo deny` pass. After that run one redundant
  line was removed and `tests/leaving.rs` extended to 13 tests, which pass; the
  whole suite next ran together with M6-6.
- **Issue gate (`tests/leaving.rs`):**
  - *No distinct destination:* the start is refused; if the destination
    disappears later, the job is blocked, the old shards stay, and it finishes
    once there is room. No stripe ever has two indexes on one account.
  - *Stops at any point:* a drain is cut off again and again after growing
    delays, with a restart each time. At every stop one whole copy counts; at
    the end there are no strays and the bytes are exact.
  - *A lost account that returns* resurrects nothing: replaced shards and those
    of deleted files count for nothing; the others only once verified.
- **Mutants:** 24 written, 16 killed at first and one did not compile. Of the
  seven survivors one showed a redundant line, now removed; the other six and
  the rewritten one are killed by stronger tests. In all 23 of 23.
- **Not tested:** Windows, CI, `cargo audit`, the mount tests, a process kill
  (stops are cancelled futures plus a reopened store), a large account.

## M6-4: background verification and repair of damage (2026-12-23, Linux)

Issue #36, ADR 0014 section 5. Local folders and synthetic data only.

- **Gate:** 514 passed, 0 failed, 33 ignored. fmt, clippy (workspace and SDK alone, `-D warnings`), and
  `cargo deny` pass.
- **Issue gate:** a corrupt and a missing shard next to a healthy mirror are
  never returned, are recorded, and are replaced by identical bytes. Two
  emptied accounts under 3+2 give exact bytes and are rebuilt; with three
  lost, reads fail with `NotEnoughShards` and the repair is visibly blocked.
  An outage records no damage and queues nothing new (`tests/scrub.rs`).
- **Mutants:** 15 in the first run, 12 killed. The survivors led to one fix
  (a shard that keeps failing now waits a quarter of a pass, so it cannot
  hold up a small pool), one redundant limit removed, and one assertion added;
  the three, adapted, were then killed.
- **Not tested:** Windows, CI, `cargo audit`, the mount tests, the daemon's
  own timer (its step is tested), a large pool.

Correction to the M6-1 record below: it says 17 mutants; there were 16
distinct ones, all killed.

## M6-3: encrypted provider credentials (issue #35, 2026-12-23)

**Scope.** ADR 0014 section 4; migration 0014. The SDK gains `Secret`,
`CredentialStore`, `FieldKind::Secret`, `IdentityMismatch`, and a direct
dependency on `zeroize`, which was already locked.

**Environment:** as for M6-1 below.

**Gate (issue #35), in `tests/secrets.rs` (6 tests) unless noted:**
- *Stale generation refused:* `only_the_current_generation_is_replaced`.
- *A crash before `replace` costs a login, never data:*
  `a_token_lost_in_a_crash_needs_a_login_and_repairs_nothing`. The crash is
  simulated: the plugin stops after the provider rotated, and the store is
  opened again.
- *Identity mismatch refused, nothing stored:*
  `a_credential_of_another_provider_account_is_refused`; through the page in
  `tests/accounts.rs`.
- *No secret in errors, pages, `Debug`, or plaintext in the state directory
  or a checkpoint:* `credentials_are_encrypted_and_bound_to_account_and_generation`,
  `credentials_survive_backup_and_restore`, and the page test. Server output
  gained no print site (`tests/log_sites.rs`).
- *Backup and restore:* `credentials_survive_backup_and_restore`.

**Results:** fmt, clippy (workspace and the SDK alone), deny: ok. All test
binaries, four at a time: 503 passed, 0 failed, 33 ignored, plus the
`plugin_startup` cases. Mutants: 15 applied, 14
killed. Two of them survived at first and got stronger assertions, and one had
to be rewritten; after that change only `tests/secrets.rs` and
`tests/accounts.rs` ran again, not the whole gate. The last one is equivalent:
a page that receives a secret's value still does not print it.

**Not run:** Windows, CI, `cargo audit`, rclone mounts, the pages in a browser.

## M6-2: accounts opened and changed while running (issue #34, 2026-12-23)

**Scope.** ADR 0014 section 3. No migration, no new dependency. The SDK gains
`check_settings`.

**Environment:** as for M6-1 below.

**Gate (issue #34):**
- *A put started before a replacement finishes on its snapshot:*
  `running_operations_finish_on_the_backend_they_started_with`
  (`tests/activation.rs`, 5 tests).
- *An account added while running takes data:*
  `accounts_added_while_running_take_data_without_a_restart`; through the
  pages in `tests/accounts.rs`, where one test no longer restarts.
- *The plugin set still needs a restart:*
  `accounts_that_failed_to_open_are_tried_again_but_plugins_need_a_restart`.
- Also: `settings_that_do_not_open_change_nothing`,
  `settings_change_without_a_restart`,
  `a_replaced_backend_no_longer_reports_for_its_account`.

**Found on the way:** opening a localdisk account again deleted the staging
file of a put still running on the earlier instance. Fixed.

**Results:** fmt, clippy (workspace and the SDK alone), deny: ok. All test
binaries, four at a time: 495 passed, 0 failed, 33 ignored, plus the
`plugin_startup` cases. Mutants (each alone in a copy): 11 applied, 11 killed.

**Not run:** Windows, CI, `cargo audit`, rclone mounts, the pages in a browser.

## M6-1: account health, deadlines, and backoff (issue #33, 2026-12-23)

**Scope.** ADR 0014 section 2: every opened backend is wrapped once
(`src/hosts/health.rs`), migration 0013, `BackendError::TimedOut` in the SDK.
No new dependency; `Cargo.lock` unchanged.

**Environment:** the WSL2 machine (Ubuntu 24.04, rustc 1.100.1). Linux only.

**Gate (issue #33), `tests/health.rs` (11):**
- *A hanging backend times out; a timed-out put is reconciled, never assumed
  absent:* `a_hanging_operation_times_out_and_its_account_goes_out`,
  `a_timed_out_put_that_was_stored_is_reconciled`,
  `a_timed_out_put_is_never_taken_for_absent`.
- *No retry storm:* `a_whole_host_outage_causes_few_requests_and_no_repair`
  (an hour's outage of a five-account host: 5 to 25 requests, no job),
  `retry_after_is_respected_and_backoff_grows`,
  `failures_of_one_burst_count_once`,
  `the_first_answer_brings_the_whole_host_back`.
- *Full and logged out are kept apart:*
  `full_and_logged_out_are_independent_and_survive_a_restart`.
- *A missing plugin is no observation:*
  `an_account_that_is_not_opened_is_not_observed`.

**Found on the way:** with placement leaving out accounts that are out, a write
during an outage was answered 507 instead of 503. Fixed (`PoolError::HostsOut`)
and tested.

**Results:** fmt, clippy (workspace and the SDK alone), deny: ok. All test
binaries, four at a time: 487 passed, 0 failed, 33 ignored, plus the
`plugin_startup` cases. Mutants (each alone in a copy): 17 applied, 17
killed; two survived at first and got tests.

**Not run:** Windows, CI, `cargo audit`, rclone mounts.

## M5-4: policy editor, previews, job pages (issue #25, 2026-12-22)

**Scope.** The pages over M5-1 to M5-3 (ADR 0013 section 5): own choice per
host on every file and folder, "replace the choices below", previews,
repair, the job list, per-host folder totals, and the confirmed offer for a
new host. No migration, no new dependency; `Cargo.lock` unchanged.

**Environment:** as for M5-3 below.

**Changed:**
- `src/http/mirrors.rs`, `src/mirrors/status.rs`, and the templates
  `mirror_card`, `mirror_preview`, `mirror_repair`, `jobs` (new).
- `src/mirrors/actions.rs`: `MirrorChange` replaces the start/remove action;
  `repair_preview`. `router` takes the mirrors with the DAV service.
- `Registry::create_host` no longer makes the host a root target. Tests that
  need one use `common::target_host`.
- Fixed: moving an entry in the browser to where it would have no target
  host answered 500; now 409 with the reason.

**Gate (issue #25):**
- *Every action is previewed, CSRF-guarded, and refused to devices:*
  `tests/mirror_pages.rs` (14) reads the forms off the pages; refused are a
  missing CSRF or preview token, a stale token, and a token for another
  choice. `device_credentials_never_administer` covers the new routes.
  Cancel, retry, and the worker count have no preview of their own.
- *Truthful directory aggregates; pages stay bounded:*
  `folder_totals_count_the_whole_subtree_truthfully_or_not_at_all`,
  `copies_on_unavailable_accounts_are_neither_complete_nor_missing`,
  `the_job_list_is_read_page_by_page`.
- Also, for the M5 gate: `a_confirmation_sent_twice_takes_effect_once`,
  `a_moved_file_is_mirrored_as_its_new_folder_says`.

**Results:**
- fmt, clippy (`-D warnings`, workspace and the SDK alone),
  `cargo deny --locked --workspace check`: ok.
- All 33 test binaries of `cargo test --locked --workspace --all-targets`,
  run four at a time: 476 passed, 0 failed, 33 ignored, plus the 9
  `plugin_startup` cases. `mirror_pages` three more runs.
- The debug binary, driven with curl over TLS: three hosts from
  `add-local-account`, offers confirmed, a 3 MB upload, copies to two more
  hosts, removal of one (its objects gone, the file read back identical).
- rclone v1.76.0 mounts on Linux, on the committed M5-4 code (`be2a3f2`):
  `cargo test --locked --test mount -- --ignored --test-threads 2 --skip
  windows::` gives 16 passed (99 s).
- The folder, preview, and job pages looked at in headless Chrome.
- Totals query on a synthetic SQLite database with 5,000 files on 3 hosts:
  1.65 s at 200,000 shards per host, so the limit was set to 50,000; not
  measured again at that limit.
- Mutants (each alone in a copy): 20 applied, 20 killed. Three survived at
  first and got tests: inheriting from a differing parent, the count of
  replaced choices, and listing a copy on a host that is no target.

- Windows 11 host, natively, from the WSL checkout (`cargo test --locked
  --workspace --all-targets --no-fail-fast --target x86_64-pc-windows-msvc`):
  the owner's first run failed in `tests/mirror_pages.rs`, whose escaping
  case used a host label that is no valid Windows folder name (test only;
  fixed). The rerun by the agent: 474 passed, 0 failed, 4 ignored, plus the
  9 `plugin_startup` cases.

- rclone.exe v1.76.0 with WinFsp against the server in WSL2: all 13
  `windows::` cases of `tests/mount.rs` passed, one at a time. 12 in one run
  (265 s); the one with a Linux client too failed there because
  `CLOUDE_POOL_RCLONE` was not set, and passed alone with both variables set.

- First CI run of PR #31: `an_interrupted_run_is_cleaned_up_and_finished_after_a_restart`
  (M5-2) failed on both systems, so the test files after `mirror_jobs` did
  not run there. The test stopped its run after a fixed 300 ms and expected
  uploads by then; now it stops once the first stripe has arrived. Test
  only. `mirror_jobs` then passed 8 runs on one core, and the whole suite on
  two cores (476 passed, 0 failed, 33 ignored).

**Not executed:** CI (see PR #31 for its later runs); a mount
against a server running on Windows;
`cargo audit` (no dependency change); previews and totals on a real large
pool; other browsers.

## M5-3: start mirroring, repair, remove a host (issue #24, 2026-12-22)

**Scope.** Owner actions on mirrors as a library API (ADR 0013 section 4):
previewed start and removal of a host for a file or directory, repair, and
filling partial copies. Migration 0012. No pages (M5-4). No new dependency;
`Cargo.lock` unchanged.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- `migrations/0012_mirror_actions.sql`: `mirror_jobs.kind`,
  `shard_objects.retiring`, and their trigger rules.
- `src/mirrors/actions.rs` (new): `Mirrors::preview`, `confirm`, `repair`.
- `src/storage/pool/retire.rs` (new): `Pool::retire`, `Pool::survivors`;
  `pins.rs` (new): read pins; `mirror.rs`: only missing slots, copied from
  other hosts or rebuilt, and `Pool::repair`.
- `src/storage/placement`: `plan_missing`; `src/namespace/policy.rs`:
  `set_targeted`. Steps of `Mirrors` never overlap.
- Tests: `tests/mirror_actions.rs` (18), the hosts harness moved to
  `tests/common/mirror.rs`, positional inserts in `tests/pool.rs` given the
  new column, version assertions 11 -> 12.

**Gate (issue #24), all in `tests/mirror_actions.rs`:**
- *Removing the last safe mirror is rejected:*
  `removing_a_needed_mirror_is_refused_and_changes_nothing`,
  `a_partial_or_retiring_or_untrusted_copy_is_no_surviving_mirror`.
- *Concurrent remove-A/remove-B:*
  `of_two_competing_removals_only_one_is_accepted`.
- *Account outage mid-removal:*
  `an_outage_of_a_survivor_stops_a_removal_midway`,
  `a_survivor_that_lost_an_object_stops_a_removal_before_any_delete`,
  `cleanup_on_an_offline_account_stays_pending_until_it_returns` (with a
  restart).
- *Policy change between preview and confirm:*
  `a_change_between_preview_and_confirm_needs_a_new_preview` (new file,
  replaced directory, other action),
  `starting_previews_the_backfill_and_keeps_exceptions`.
- *Retained-version and reader pins:*
  `removing_a_host_deletes_its_copies_and_nothing_brings_them_back` (the
  overwritten version is in scope),
  `a_removal_waits_for_a_read_that_knows_only_the_removed_copy`.
- Also: repair replaces only missing and invalid shards, and takes an
  outage for neither; a stopped removal is refilled; a failed delete never
  counts as a copy again; cancel and retry; a late commit; a revoked
  session.

**Results:**
- fmt, clippy (`-D warnings`, workspace and the SDK alone): ok.
- All 32 test binaries of `cargo test --locked --workspace --all-targets`,
  run four at a time: 460 passed, 0 failed, 33 ignored, plus the 9
  `plugin_startup` cases. `mirror_actions` and `mirror_jobs` three more
  runs each.
- `cargo deny --locked --workspace check`: ok.
- Mutants (each alone in a copy; `mirror_actions`, `mirror_jobs`, and unit
  tests): 26 applied, 26 killed. Five survived at first and got tests:
  account reuse in a stripe, the reconciler counting retiring shards, a
  removal kept when the host is a target again, the retiring mark skipped,
  and the token ignoring the node.

**Not executed:** CI (Linux, Windows), Windows at all; rclone mounts (reads
now take a pin; the handler is unchanged); `cargo audit` (no dependency
change); a removal inside a running `serve`; a crash (kill) in mid-removal,
only a clean reopen with a blocked job; large trees.

## M5-2: durable mirror jobs (issue #23, 2026-12-21)

**Scope.** Backfill of committed versions to the hosts their policy
targets: durable jobs, the reconciler, a bounded worker with a configurable
count, cancel and retry, recovery at start, and the change to ADR 0007 the
owner approved (ADR 0013 section 3). Migration 0011. No new dependency;
`Cargo.lock` unchanged.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- `migrations/0011_mirror_jobs.sql`: `mirror_jobs`; `shard_objects`
  rebuilt with `attempt` and partial unique indexes on live slots and live
  objects; insert/update rules let a committed version gain rows only
  under a running job of its host and attempt; reservations likewise.
- `src/storage/pool/mirror.rs` (new): `Pool::mirror` (clean earlier
  attempts, plan under the claim, decode and re-encode per stripe, MAC
  check against the recorded copies, upload, record, settle usage).
- `src/storage/placement`: `reserve_mirror_in`.
- `src/mirrors.rs` (new): `Mirrors` (open with recovery, `step`,
  `reconcile`, `cancel`, `retry`, `jobs`, `workers`/`set_workers`).
- `serve` runs the worker (`mirrors: opened`; a step at start, then every
  minute); `Dav::shared_pool`.
- `rows::set_state` moves only a slot's live row.
- Tests: the schema helpers undo 0011 (restoring the 0004 table and
  rules); version assertions 10 -> 11.

**Gate (issue #23):**
- *Backfill converges:* `a_new_target_is_backfilled_and_serves_reads_alone`
  (current and overwritten versions, nothing for an empty file; B alone
  serves every file; a second pass finds nothing; usage counted once, no
  reservation left).
- *A full or undersized host stays a visible blocked target:*
  `an_undersized_target_stays_blocked_and_is_retried_later` (reason shown,
  nothing recorded on the host, retried only after 15 minutes, no second
  job; a 1+2 file still fits).
- *Policy change during an upload:*
  `a_policy_change_or_cancel_during_a_run_stops_it_and_removes_its_upload`
  (excluded mid-run: cancelled with the reason, B left empty; the owner's
  cancel: same, and kept).
- *Restart mid-job:* `an_interrupted_run_is_cleaned_up_and_finished_after_a_restart`
  (stopped after some uploads, queued again at start, the old attempt
  deleted, one copy; a stop after the last stripe keeps the copy).
- *Duplicate submissions:* one job per version and host across repeated
  passes (first test), retry refused for done jobs.
- *Stale job, no double copies:*
  `a_failed_run_leaves_nothing_and_a_retry_completes` (failed put: nothing
  left, then a second attempt completes with exactly one copy),
  `cancelled_jobs_wait_for_a_retry_or_a_policy_change`,
  `open_jobs_of_deleted_files_and_excluded_hosts_become_obsolete`.
- Also: `committed_versions_gain_shards_only_through_a_running_job`
  (database rules: no job, wrong attempt, job not running, two live rows
  in a slot, delete), `a_shard_that_encodes_differently_from_its_record_is_never_uploaded`,
  `the_worker_count_is_a_bounded_setting`; `serve` prints
  `mirrors: opened` (`tests/http_tls.rs`).

**Results:**
- `cargo fmt --all -- --check`: ok.
- `cargo clippy --locked --workspace --all-targets -- -D warnings` and the
  SDK alone: ok.
- `cargo test --locked --workspace --all-targets`: 440 passed, 0 failed,
  33 ignored, three runs; `tests/mirror_jobs.rs` alone three more runs.
- `cargo deny --locked --workspace check`: advisories, bans, licenses,
  sources ok.
- Mutants (each applied alone in a copy; `mirror_jobs` and `pool` tests):
  14 applied, 12 killed: claim check removed, MAC comparison removed,
  cleanup skipped, usage not settled, complete hosts queued, cancelled
  jobs queued again, obsolete jobs kept, the owner's cancel overwritten,
  no requeue at start, live-slot index dropped (killed after adding a
  same-slot case), trigger ignoring the job state for inserts and for
  stores. Two survive as equivalent: the step's retry-time pre-filter
  (the claim checks the time again) and `set_state` matching `absent`
  rows (it runs only on versions that have attempt-0 rows alone).

**Not executed:** CI (Linux, Windows) until pushed; rclone mounts (the
mount path is unchanged; the worker runs beside it); `cargo audit` (no
dependency change); the worker loop in a running `serve` beyond its
start message; large pools (the reconciler's full scan is a marked
shortcut).

## M5-1: mirror policy model and effective targets (issue #22, 2026-12-21)

**Scope.** Per-host include/exclude/inherit choices on directories and
files, effective targets from the root down, the policy generation, and
writes routed by policy (ADR 0013, owner decisions of #21). Migration
0010. No backfill, removal, or pages yet (M5-2 to M5-4). No new
dependency; `Cargo.lock` unchanged.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- `migrations/0010_mirror_policy.sql`: `mirror_choices`,
  `mirror_settings` (generation, `min_complete_mirrors` 2, `workers` 2);
  every existing host becomes a root include.
- `src/namespace/policy.rs` (new): `MirrorChoice`, `mirror_choices`,
  `set_mirror_choice` (fenced, raises the generation), `mirror_targets`,
  `mirror_targets_of`, `write_targets`, `mirror_generation`.
- `NamespaceError::{HostNotFound, NoMirrorTarget}`; a move that takes
  away a node's last target is refused in its transaction.
- `Registry::create_host` adds the host as a root include.
- `/dav` PUT uses the path's targets, COPY the destination parent's;
  `NoMirrorTarget` is 507.
- Tests: the schema helpers undo 0010 too; version assertions 9 -> 10.

**Gate (issue #22):**
- *The section 2 example gives the documented target sets:*
  `the_documented_example_gives_its_target_sets` (also new-child
  inheritance, kept exceptions, back to inherit).
- *A host whose accounts lack their plugin keeps its membership:*
  `unavailable_accounts_get_no_data_and_their_files_are_not_missing`
  (without the plugin and with it disabled, the host is still a write
  target; data goes to the opened accounts only).
- *Moves between differently-policied directories:*
  `moves_keep_their_own_choices_and_inherit_the_rest` (own choices kept,
  last-target move refused with nothing changed, deleted nodes keep their
  choices).
- *Unequal host account counts (5/8/13 and an undersized host):*
  `writes_go_only_to_the_mirror_targets_of_their_path` (13 excluded gets
  nothing; 5 and 8 complete; the 4-account host cannot take 3+2).
- Also: `writes_need_a_target_and_choices_are_checked` (no host, missing
  parent, root exclude, unknown host or path, generation steps),
  `an_upgraded_pool_keeps_every_host_as_a_target` (version 7 -> 10),
  `writes_follow_the_mirror_policy_of_their_path` (PUT, COPY, MOVE
  refused with 507 and nothing created; allowed again after inherit).

**Results:**
- `cargo fmt --all -- --check`: ok.
- `cargo clippy --locked --workspace --all-targets -- -D warnings` and the
  SDK alone: ok.
- `cargo test --locked --workspace --all-targets`: 430 passed, 0 failed,
  33 ignored, three runs.
- `cargo deny --locked --workspace check`: advisories, bans, licenses,
  sources ok (duplicate-version warnings only, as before).
- Mutants (each applied alone in a copy, its focused test run): 15 of 15
  killed: choice order reversed, excludes ignored, the node's own choices
  skipped, root exclude stored, unknown host accepted, no generation
  bump, empty targets allowed, new names taking the root's targets, the
  move check removed or always on, new hosts not targeted, DAV writes to
  the root's targets, COPY using its own path, migration without root
  includes.

**Not executed:** CI (Linux, Windows) until pushed; rclone mounts (no
mount-visible change except 507 for writes with no target, which only a
library policy change can cause before M5-4); `cargo audit` (no
dependency change).

## M4-4: backup settings page and scheduled backups (issue #8, 2026-12-21)

**Scope.** The backup page over the M1b-5 service, a schedule run by the
daemon, and a record of every run (ADR 0008 section 3a). Migration 0009;
no new dependency. Restore stays the offline CLI operation.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- `migrations/0009_backup_schedule.sql`: `backup_settings.schedule_minutes`
  (default daily), `backup_runs`.
- `src/backup/runs.rs` (new): `Backups::run`, `due`, `runs`,
  `checkpoints`; `BackupHandle` (request, step, wait). `src/backup/mod.rs`:
  `set_settings` (all settings checked before any changes);
  `backup_now` reads destinations and retention only.
- `src/http/backups.rs` (new), `templates/backups.html`; routes; `router`
  takes the handle; `serve` opens the backup service beside the pool and
  runs the daemon task beside the server.
- Tests that build version-7 databases undo 0009 too
  (`common::schema::undo_0009`); version assertions are 9.

**Gate (issue #8):**
- *Settings changed in the page are what the next checkpoint uses:*
  `settings_changed_in_the_page_are_what_the_next_checkpoint_uses` (a
  folder, then an account instead: each next checkpoint has exactly those
  copies; retention 2 retires the first; a refused save changes nothing).
- *A scheduled run that cannot reach a destination is reported, not
  silent:* `a_scheduled_run_that_cannot_reach_a_destination_is_reported`
  (a removed folder: the run is "partial", its record and the page name
  the folder and the error, the copy is marked; only that folder: "failed",
  the recovery point stays at the last complete checkpoint; due only after
  a whole interval; never without a schedule).
- Also: `the_run_record_is_bounded` (100 runs), the page without a data
  key (501), device credentials refused on the three routes, `serve`
  opening the backup service in the restored-checkpoint binary test.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **424 passed, 0 failed, 33 ignored**, three runs (before: 419) |
| `cargo deny --locked --workspace check` | ok |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**Mutation check.** 13 mutants, all **killed**: interval or schedule-off
ignored, partial shown complete, failed shown partial, failure detail
dropped, a request ignored, the run record unbounded, the schedule not
saved or not range-checked, "running" never shown, a run allowed with
backups off, copy problems hidden, a non-atomic save.

**rclone mounts on the M4 branch** (`m4-ui` at `d3c7c31`, run
2026-12-21 from WSL2; rclone v1.76.0, the M3-4 copies):

| Command | Result |
|---|---|
| `CLOUDE_POOL_RCLONE=... cargo test --locked --test mount -- --ignored --test-threads 2 --skip windows::` | **16 passed** (98 s) |
| `CLOUDE_POOL_RCLONE=... CLOUDE_POOL_RCLONE_WINDOWS=... cargo test --locked --test mount -- --ignored --test-threads 1 windows::` | **13 passed** (274 s) |

No rclone process or mount was left afterwards. A mount against a server
running on Windows is still not tested.

**Not tested:** the daemon loop itself in a running server (it waits up
to a minute, then calls the tested `BackupHandle::step` and prints the
run); "back up now" end to end over TLS. Visual check of the page with
headless Chrome, light scheme only.

**Not run:** CI, Windows, the rclone mount tests, dark scheme, narrow
screens.

## M4-3: host and account administration (issue #7, 2026-12-21)

**Scope.** Host and account pages built from the compiled plugins'
descriptors (ADR 0012 section 15, "As implemented (M4-3)"): create hosts,
add accounts of any enabled plugin after its `validate`, enable and
disable, and the explicit "check account". No migration, no new
dependency. `add-local-account` stays as a CLI.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- `src/http/accounts.rs` (new), `templates/hosts.html`, `host.html`,
  `account_form.html`; routes in `src/http/mod.rs`; `router` takes an
  `AccountAdmin` (registry, capacity ledger, plugins); `serve` passes it.
- `Registry::add_account`: the plugin's `validate`, then one transaction;
  localdisk keeps `add_localdisk_account`'s root checks.
- `Pool::backends`, `PluginSet: Clone`.
- Test plugins `test.form` (every field kind) and `test.quiet` (counts
  every call) in `tests/common/plugin.rs`.

**Gate (issue #7):**
- *Installing a plugin creates no account and sends no traffic:*
  `installing_a_plugin_creates_no_account_and_sends_no_traffic` (the
  pages list the plugin and render its form; no account exists and the
  plugin's `validate` and `open` were never called).
- *A test plugin's fields render and validate without core changes:*
  `a_test_plugins_fields_render_and_validate_without_core_changes`
  (inputs per kind, help, required, "fixed once the account exists";
  every bad value reported at its field, values kept and escaped; storage
  and label conflicts; after a restart opened, checked, capacity shown).
- *Device credentials never reach these pages:* the eight new routes in
  `device_credentials_never_administer`, alone and with a session cookie.
- Also: localdisk accounts from the form keep root and state-directory
  protection; accounts of missing or disabled plugins stay listed with
  their reason, can be disabled and enabled, cannot be checked; a check
  confirms a provider account (refused while the provider reports none);
  without a data key accounts are added but not opened.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **419 passed, 0 failed, 33 ignored**, three runs (before: 412) |
| `cargo deny --locked --workspace check` | ok |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**Mutation check.** 11 mutants, all **killed**: an unopened account shown
opened, unconfirmed ignored, a check that skips the confirmation or does
not record capacity, "check" offered for unopened accounts, field errors
dropped, values not kept, the localdisk path bypassed, the location note
dropped; a disabled plugin still usable and a valid choice not kept on a
refused form were killed after adding tests for them.

**Visual check.** Hosts, host, and account form pages screenshotted
with headless Chrome (light scheme only).

**Not run:** CI, Windows, the rclone mount tests, dark scheme, narrow
screens (the account table is wide).

## M4-2: file and version detail, folder summaries (issue #6, 2026-12-21)

**Scope.** A file's page shows its current version, placements per host
and account, and its protection level; a folder's page totals its direct
children and each listed file's complete hosts. Owner decision: backlogs
and verification times show "not tracked yet" until M5/M6. No migration,
no new dependency.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- `Pool::placement` (`src/storage/pool/mod.rs`, `rows.rs`): per-account
  stored/unknown/absent shards, bytes, index mask, availability in this
  run; the weakest stripe's distinct indexes on available accounts,
  streamed over the rows (`shortcut:` comment with its trigger).
- `Namespace::dir_summary`: one aggregate over a folder's direct children.
- `src/http/files.rs`, `templates/files.html`: the detail and summary
  views; `host_state` classifies a host's copy.
- `docs/namespace-and-mirrors.md` section 4 ("As implemented (M4-2)").

**Gate (issue #6):**
- *Counters handle partial, degraded, and blocked copies:*
  `placement_counts_complete_partial_and_unplaced_hosts` (a complete
  host, a partial one with a failed shard, an undersized host with no
  rows), `placement_protection_counts_only_available_accounts` (0, 2, 3
  accounts away: weakest stripe 5, 3, 2; unavailable shards still count
  as stored), `host_states_tell_complete_degraded_partial_and_missing_copies_apart`,
  and the page test (a host added later shows "no copy", "1 of 2 hosts
  complete"). "Blocked" shows as "no copy": why a host was not placed is
  known only while the write runs and is not stored before M5.
- *Summaries are bounded:* `dir_summary` aggregates the direct children
  only (the page says so); copies are computed for the listed files only
  (at most 100).
- Page test `browser_pages_show_placements_and_folder_totals`: totals,
  "namespace only", copies, version, profile, protection, host and
  account rows, the two "not tracked yet" rows, an empty file.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **412 passed, 0 failed, 33 ignored**, three runs (before: 408) |
| `cargo deny --locked --workspace check` | ok |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**Mutation check.** 8 mutants: availability ignored, the weakest stripe
counting unavailable accounts, failed shards not counted, wrong index
masks, empty files miscounted, a degraded copy shown complete, copies
always complete: **killed** (the last after adding a second host to the
page test). A stripe with no stored row at all treated as fine: killed
only by an unrelated timing test under load (6 of 6 runs pass alone); no
test reaches the branch, because a committed version always has one
complete host. It stays as a guard.

**Visual check.** File detail and folder pages screenshotted with
headless Chrome (light scheme only).

**Not run:** CI, Windows, the rclone mount tests, dark scheme, narrow
screens.

## M4-1: file browser over the shared namespace services (issue #5, 2026-12-21)

**Scope.** `/admin/files/<path>` lists directories page by page and shows
files; new folder, rename, move, and delete are forms posted to
`/admin/files-do/*`. No migration, no new dependency.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- `src/http/files.rs` (new), `templates/files.html`, routes in
  `src/http/mod.rs`, a link from the overview, styles.
- `src/http/dav/href.rs`: `path_under`/`href_under`, so the browser decodes
  and encodes paths exactly like `/dav`.
- `NodeId::new` (public), for pins a page sends back; `Dav::namespace`.
- `docs/namespace-and-mirrors.md` section 4 ("As implemented"),
  `docs/architecture.md`, ADR 0010 section 7.

**Gate (issue #5):**
- *Browser and mount observe the same tree, including empty directories,
  after changes from either side:* `the_browser_and_a_mount_change_one_tree`
  (browser mkdir seen by PROPFIND; MKCOL of an empty directory seen by the
  browser; browser rename and move seen and read through `/dav`; browser
  delete of a subtree, then 404 on both sides).
- *Safe pagination:* `browser_listings_are_paginated` (230 entries: three
  pages of at most 100, each entry once).
- *Names escaped and round-trip:* `names_round_trip_escaped_through_both_doors`
  (`a & 'ü' 100% 日本`: escaped in text and attributes, percent-encoded in
  links, the same entry through `/dav`). Markup and double quotes cannot
  occur: the naming profile refuses `<`, `>`, and `"`, and the browser
  answers 400 (`browser_changes_are_pinned_never_replace_and_honor_locks`).
- *A mount credential is refused on every admin route:* the new routes
  were added to `device_credentials_never_administer`.
- Also: a page shown before the file was replaced cannot delete it (409);
  a rename never replaces an entry (409); a device's lock refuses the
  owner's browser (423); the root has no change forms and cannot be
  deleted; a forged CSRF token changes nothing (403).

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **408 passed, 0 failed, 33 ignored**, twice (before: 404) |
| `cargo deny --locked --workspace check` | ok |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**Mutation check.** 6 mutants: delete without its pin, move replacing,
page size 1000, names rendered `|safe`, no next-page link: **killed**.
A move run as the system actor instead of the owner's session
**survived**: the session guard refuses an ended session before the
change starts, and the system actor honors locks too, so only a
revocation racing the change (between guard and commit) would show it.
The fence itself is tested in the namespace tests; its wiring here is not.

**Visual check.** Folder and file pages screenshotted with headless
Chrome (light scheme only).

**Not run:** CI, Windows, the rclone mount tests (the "same tree" gate
item is tested through the router, not through a real mount), dark
scheme, narrow screens.

## Admin pages from templates, one stylesheet (issue #4, 2026-12-21)

**Scope.** The owner chose option 2 of issue #4: server-rendered pages
from compile-time templates, one embedded stylesheet, no scripts. The
existing pages (sign-in, overview, device created, messages) are ported;
no behavior changes besides the look. Dependency: askama 0.16.1 (default
features off), with askama_macros, askama_derive, askama_parser, winnow,
and rustc-hash new in the lock. No migration.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- `src/http/html.rs`: `render(status, template)`; `GET /static/admin.css`
  from `static/admin.css` (`include_str!`). The hand-written `escape`,
  `page`, `button`, and `csrf_field` are gone, with `escape`'s unit test.
- `src/http/admin.rs`, `templates/`: one template per page; a macro for
  the one-button forms.
- `src/http/mod.rs`: CSP `style-src 'self'`; the stylesheet route is public.
- ADR 0010 section 7, `docs/rust-implementation.md`, `docs/architecture.md`,
  `docs/handoff.md`: the decision and the crate.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **404 passed, 0 failed, 33 ignored** (before: 405; `escape`'s unit test removed) |
| `cargo deny --locked --workspace check` | advisories, bans, licenses, sources ok |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**Tests:** `tests/http.rs` checks the CSP (`style-src 'self'`, no script
source, no `unsafe`), the stylesheet's type, headers, and that it loads
nothing (`url(`, `@import`), that the sign-in page links it and has no
script or inline style, and the escaped hostile device label (askama
writes numeric entities: `&#60;script&#62;`).

**Mutation check.** 4 mutants: the label rendered `|safe`, no
`style-src`, a `script-src` added, the stylesheet not linked. **All
killed.**

**Visual check.** The sign-in and overview pages, rendered by the tests,
were screenshotted with headless Chrome (light scheme). The dark scheme,
narrow screens, and other browsers were not looked at.

**Not run:** CI, Windows, and the rclone mount tests.

## Small fixes after the code audit (2026-12-21)

**Scope.** Step 4 of the plan after the code audit: findings 6, 11, 16,
17, 18, and 20. No migration, no new dependency.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- **6, `src/storage/pool/{read,rows}.rs`:** a read loads only the shard
  rows of the stripes its range covers. SQLite still walks the version's
  primary-key entries (`host_id` precedes `stripe`); marked `shortcut:`
  with the index to add if large files read slowly.
- **11, `src/hosts/localdisk.rs`:** a listing's cursor comes from the
  page's last name, so a page whose objects were all deleted meanwhile no
  longer ends the listing.
- **18, `src/storage/pool/write.rs`:** a shard absent after every attempt
  keeps the last attempt's error instead of none.
- **20, `src/keys.rs`, `src/storage/format/keys.rs`:** the key read from
  the key file, opened from an envelope, or generated reaches `DataKey`
  through `Zeroizing` (`DataKey::from_secret`), without a plain copy. A
  move can still leave bytes on the stack.
- **16:** outdated text in `src/storage/pool/mod.rs`,
  `docs/architecture.md`, `docs/rust-implementation.md`, and a misplaced
  doc comment in `src/hosts/faulty.rs`.
- **17:** paths in logged namespace and pool errors are kept on purpose,
  as the owner's own names; `tests/log_sites.rs` says so, and
  `BackendError` repeats the ADR 0012 rule that plugin error texts carry
  no secret.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **405 passed, 0 failed, 33 ignored**, twice (before: 404) |
| `cargo deny --locked --workspace check` | exit 0 |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**New tests:** `a_page_emptied_during_the_listing_keeps_its_cursor`
(localdisk, with a test hook that deletes the page's objects after the
directory read); `an_unfound_ambiguous_upload_is_retried_only_under_settled_absence`
now also fails every attempt and checks the kept cause.

**Mutation check.** 4 mutants: stripe range one short, stripe range
starting late, cursor from the remaining objects, cause dropped. **All
killed.**

**Not run:** CI, Windows, and the rclone mount tests. That a read loads
fewer rows, and that keys are wiped, have no test: one is a cost, the
other not observable from a test.

## WebDAV: revoked downloads, ETag conditions, lock loading, namespaces (2026-12-21)

**Scope.** Step 3 of the plan after the code audit: findings 13, 15, and
19, and a double-escaped namespace found while fixing finding 1. No
migration, no new dependency.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- **`src/http/dav/body.rs`, `src/auth/mod.rs`:** a download checks its
  credential every `DavOptions::revocation_check` (60 s) and ends once it
  is revoked or past its absolute expiry (`Grant::ended`). An owner
  session's idle limit does not count.
- **`src/http/dav/mod.rs`:** `If-Match` and `If-None-Match` read every
  header line; `If-None-Match` compares weakly. PROPFIND loads the live
  locks only for `allprop` or `lockdiscovery`.
- **`src/http/dav/xml.rs`:** a namespace is unescaped when parsed, so it
  is written back escaped once (`urn:a&amp;b`, not `urn:a&amp;amp;b`).

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **404 passed, 0 failed, 33 ignored**, twice (before: 398) |
| `cargo deny --locked --workspace check` | exit 0 |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**New tests:**
- `tests/dav.rs`: a device revoked mid-download ends the body with an
  error, short of its length, while a valid device downloads everything;
  an owner session's download continues past the idle limit and ends at
  logout; a weak tag on a second `If-None-Match` line gives 304 on GET and
  412 on PUT, and the file is unchanged.
- Unit tests: header lines and comparisons; a namespace with `&amp;` and a
  character reference; which PROPFIND bodies need the locks.

**Mutation check.** 10 mutants: the revocation check never ends a
download; an owner session always counts as ended; its idle limit counts;
only the first header line is read; no weak comparison; weak comparison
for `If-Match` too; the namespace is not unescaped; `allprop` or
`lockdiscovery` gets no locks. **All killed.** The two session mutants
first survived, before the session test existed.

**Not run:** CI, Windows, and the rclone mount tests. No test shows that
a PROPFIND without `lockdiscovery` skips the lock query; that is a cost,
not a behavior.

## Backup fixes; a flaky test of the previous step (2026-12-21)

**Scope.** Step 2 of the plan after the code audit: findings 7, 8, and 9.
No migration, no new dependency.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- **`src/backup/restore.rs`:** the restored checkpoint gets copy rows
  (`planned`) for the destinations configured in its snapshot, so
  retention deletes its parts. Before, they stayed forever (reproduced in
  the audit). Envelopes that cannot be read give `EnvelopesUnreadable`
  instead of `WrongRecoveryKey`. A source that cannot be listed is
  reported once, not twice.
- **`src/backup/mod.rs`:** a backup that fails on this side marks its
  checkpoint `failed` and deletes what it uploaded at once, instead of
  leaving it `writing` until the next open.
- **`src/storage/pool/write.rs`:** the blocking encoder of a dropped write
  removes its own stripe files when it fails.

**The flaky test.** `on_the_wire_a_client_gone_during_an_upload_or_copy_leaves_nothing_behind`
(previous entry) failed 2 of 10 runs. It waited for the version to be
abandoned, but the cleanup deletes the objects after that: the failing
runs saw 6 live shard rows and 5 reservations. It now waits up to 20 s
for the whole end state. The race of the encoder's late stripe files was
also real; the encoder change above removes it. After both: 30 of 30
runs passed.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **398 passed, 0 failed, 33 ignored**, twice (before: 395) |
| `cargo deny --locked --workspace check` | exit 0 |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**New tests (`tests/backup.rs`):** a backup whose second part cannot be
staged fails at once and leaves no part at either destination, and the
next one works; a restored checkpoint is retired by the next backup and
its parts are deleted at the local directory and the account; corrupt
reads with the right recovery key give `EnvelopesUnreadable`; an
unavailable second source is reported once.

**Mutation check.** 5 mutants: the failed backup is not marked, or not
cleaned up; restore records no copies; unreadable envelopes are reported
as a wrong key; a source is named twice. **All killed.** The encoder
change has no test of its own: the late file appears only in a race.

**Not run:** CI, Windows, and the rclone mount tests.

## Dropped uploads and write slots (2026-12-21)

**Scope.** Step 1 of the plan after the code audit: findings 2 and 4.
Issue #12 (known limit). No migration, no new dependency.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- **`src/storage/pool/dropped.rs`** (new): `StagedGuard` and
  `Pool::abandon_dropped`. Write and copy guard what they stage; staging
  files of a write are named by version.
- **`src/http/dav/mod.rs`:** PUT guards its version until the commit;
  `Dav::cleanup`; write slots shared by PUT and COPY
  (`DavOptions::max_concurrent_writes`, 16, and `write_permit_wait`, 30 s).
- **`src/cli.rs`:** `serve` runs `Dav::cleanup` beside the listener.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **395 passed, 0 failed, 33 ignored** (before: 390) |
| `cargo deny --locked --workspace check` | exit 0 |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**New tests:**
- `tests/dav.rs`: a client that drops its connection during a COPY and then
  during a PUT, on loopback TLS. Each time, without a restart: no staged
  version, no live shard row of an abandoned version, no reservation, no
  staging file; the source is unchanged. Before this change the same run
  left both versions staged and six staging files. Also: a second PUT and
  a COPY get 503 while one write holds the only slot, and MKCOL does not
  wait.
- `tests/pool.rs`: a write dropped mid-stripe is abandoned without a
  restart, and the next call finds nothing; a guard dropped after a commit,
  or after an abandonment, deletes nothing; a commit dropped while it
  waits for SQLite's write lock, held by another connection, leaves its
  guarded version to the cleanup, and the writer connection works
  afterwards. That is a PUT whose client goes away during the final
  transaction.

**Mutation check.** 8 mutants: the guard hands nothing over; a committed
version is treated as abandoned; staging files are kept; write guards
nothing; PUT or COPY takes no slot; the cleanup does nothing;
`Pool::guard_staged` guards nothing. **All killed.** The slot mutants
first hung the test; it now fails within 10 s. The line in the PUT
handler that takes the guard is not mutated: over the wire, a drop
cannot be placed between the upload and the commit reliably, because no
await separates them. The pool test covers the same sequence.

**Test helper.** `keys_initialize_once_and_load_after_restart` failed
once with `AlreadyLocked` when it reopened its state directory, then
passed 15 times in a row. Likely cause: the backup tests that start the
binary run beside it, and a child process keeps a copy of every open file,
including the lock file, until it runs the binary. `tests/common`
now waits up to a second for the lock. The server starts no processes.

**Not run:** CI, Windows, and the rclone mount tests. `serve` running
`Dav::cleanup` is not tested through the binary; the tests run it beside
the router as `serve` does.

## Audit fixes - PROPFIND size, key file, file modes, XML names, closed pipes (2026-12-17)

**Scope.** Five findings of a read-only code audit, approved by the owner.
The other findings are planned, not fixed. No migration, no new dependency.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- **`src/http/dav/`:** element names of an XML body take at most 16 KiB,
  counting the namespace for each element (413). Before, a 7.7 KB PROPFIND
  got 2.4 MB per entry. Pages of a listing shrink when the requested names
  are long. Names and characters that XML does not allow get 400; before,
  `a&b` was written back, also from a stored lock owner.
- **`src/keys.rs`, `src/backup/restore.rs`:** `init-keys` and `restore`
  refuse to replace a key file that is damaged or another pool's.
- **`src/cli.rs`:** `init-keys` shows the recovery key before the commit; if
  it cannot be shown, no keys exist.
- **`src/metadata.rs`, `src/state.rs`:** on Unix the database is 0600, also
  an existing one, and the staging directories are 0700.
- **`src/http/mod.rs`, `src/cli.rs`:** a closed output pipe no longer panics
  the running server.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **390 passed, 0 failed, 33 ignored** (before: 380) |
| `cargo deny --locked --workspace check` | exit 0 |
| `cargo audit --no-fetch` | exit 0, with the local advisory database |

**Mutation check.** 14 mutants, each removing or weakening one of the
changes. **All killed.**

**Not run:** CI, Windows, and the rclone mount tests. No test makes
`accept()` fail with a closed pipe; the shutdown line is tested instead.

## M4-0b-3 - plugin allowlist, plugin listing, provider accounts (2026-12-17)

**Scope.** Issue #3, ADR 0012 sections 8 and 10, decisions D4 and D6. It
completes M4-0b.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- **SDK (`backend/`):** `PluginInfo::provider_account`,
  `Backend::provider_account` (default `None`), and a check of it in
  `contract::run`.
- **`src/hosts/registry.rs`:** `confirm_provider_account`.
- **`src/storage/pool/`, `src/backup/mod.rs`:** accounts that wait for
  their confirmation get neither shards nor backups.
- **`src/cli.rs`:** `serve --plugins`, the `plugins` command, and a line
  per account that waits for its confirmation.
- `src/hosts/faulty.rs`: `Faults::set_provider_account`.
- No migration and no new dependency.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **380 passed, 0 failed, 33 ignored** (M4-0b-2: 378), plus `plugin_startup`: 9 of 9 cases (before: 5) |
| `cargo deny --locked --workspace check` | advisories, bans, licenses, sources ok |
| `cargo audit` | exit 0 |

**New tests:**
- `tests/availability.rs`: six accounts of a plugin that needs the
  confirmation, two of them in one provider account. No data and no backup
  before it; an unreachable provider, no identity, and an empty identity
  confirm nothing; four confirmed accounts are too few and the fifth counts
  at once; the second account of one provider account is refused and stays
  empty; a confirmed identity cannot change; all of it survives a restart.
- `tests/plugin_startup.rs`, the real command line in a synthetic
  deployment: the listing; an unknown id in `--plugins` (exit 2, state
  directory untouched); accounts per plugin; `serve` with and without
  `--plugins`, naming disabled, missing, and unconfirmed accounts.
- `tests/backend.rs`: two broken backends for the new suite check.
  `src/cli.rs`: argument parsing.

**Mutation check.** 17 mutants in the SDK suite, the registry, placement,
backups, the fault wrapper, and the command line. One did not compile and
was replaced. **All killed.**

**M4-0b as a whole** (issues #1-#3). Each point of the gate in
`docs/roadmap.md` has a passing test on Linux:
- migration 0008: `tests/migration_0008.rs`, and the pre-0008 checkpoint in
  `tests/http_tls.rs`;
- the start without a plugin, and its return: `tests/availability.rs`;
- unavailable is never `NotFound` or absent: `tests/availability.rs`, and
  the 503 in `tests/http_tls.rs`.

**Not run:** CI and Windows for M4-0b-2 and M4-0b-3 (pending when this was
written); the rclone mount tests. No real provider was contacted.

## M4-0b-2 - accounts opened one by one, with reasons (2026-12-17)

**Scope.** Issue #2, ADR 0012 sections 12 and 14; finding F5 and the
registry half of F4.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- **`src/hosts/registry.rs`:** `AccountBackend::Plugin` with a stored,
  missing, or invalid configuration. An unknown plugin id or a damaged
  configuration no longer fails account listings. New:
  `add_plugin_account`.
- **`src/storage/pool/mod.rs`:** `BackendSet::open` opens each account on
  its own and records an `AccountUnavailable` reason.
- **`src/plugins.rs`:** `PluginSet::enable_only` and `is_enabled`.
- **`src/cli.rs`:** `serve` prints each unavailable account.
  **`src/backup/mod.rs`:** a failed backup destination names the reason.
- No migration and no new dependency.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **378 passed, 0 failed, 33 ignored** (M4-0b-1: 368), plus `plugin_startup`: 5 of 5 cases |
| `cargo deny --locked --workspace check` | advisories, bans, licenses, sources ok |
| `cargo audit` | exit 0 |

**New tests** (`tests/common/plugin.rs` is the second, test-only plugin):
- `tests/availability.rs` (7):
  - the two-start comparison of ADR 0012 section 14: the same interrupted
    write and checkpoint, started without and with the plugin. Both
    abandon the write and fail the checkpoint. The only tables that differ
    are `shard_objects`, `checkpoint_copies`, and `capacity_reservations`,
    and in the compared rows only for the plugin's accounts. Starting
    again with the plugin gives every table the same rows as the start
    that had it all along;
  - one account per reason, next to accounts that open; a repaired one
    opens again; a missing or a disabled plugin gives all its accounts one
    reason;
  - files on other hosts are read; a file only on unavailable accounts is
    still listed and fails with `NotEnoughShards`; new data goes to opened
    accounts only; the same data is served when the plugin returns;
  - accounts disabled by the owner are still opened, read, and cleaned;
  - new accounts and settings count from the next start;
  - an account is stored completely or not at all; a backup names the
    reason.
- `tests/http_tls.rs`: the real binary serves with one folder gone and
  another host's plugin missing. It names all six accounts, serves and
  stores files, and answers 503 for the file it cannot reach.
- `tests/plugins.rs`: the enabled subset. `src/hosts/registry.rs`: the
  settings text.

**Correction to ADR 0012 section 14.** The criterion there did not mention
reservations. A start without the plugin keeps the reservations of the
objects it could not delete; they still take up space.

**Mutation check.** 21 mutants in the registry, the set, the plugin set,
the pool and backup cleanup, placement, and the command line; each was
checked to compile. **All killed** in the first run.

**Known gap (existed before):** a localdisk account whose mount point
exists but is not mounted at startup opens as an empty account (ADR 0012
section 14).

**Not run:** CI and Windows (pending when this was written); the rclone
mount tests; the `plugin disabled` case through the binary (no option sets
it before issue #3).

## M4-0b-1 - migration 0008, plugin accounts in the schema (2026-12-17)

**Scope.** Issue #1, ADR 0012 section 11: the schema part of M4-0b. No
code creates, opens, or reads plugin accounts yet (issue #2).

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Changed:**
- **`migrations/0008_plugin_accounts.sql` (new):** a `-- no-transaction`
  rebuild of `accounts` that only relaxes the backend CHECK, plus
  `account_storage` and `account_settings`.
- **Corrections to the ADR procedure:** the new trigger that queries
  `accounts` is dropped before the rebuild too, or a re-run fails; and a
  database without accounts gets the AUTOINCREMENT mark 0, not NULL. Both
  were first seen in a scratch probe with Python's SQLite 3.45.1 and are
  now covered by tests on the bundled SQLite.
- **`account_settings` references `account_storage`**, which keeps
  localdisk accounts out of it (an addition to the ADR).
- `src/metadata.rs`: only its unit test changed.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **368 passed, 0 failed, 33 ignored** (before: 361), plus `plugin_startup`: 5 of 5 cases |
| `cargo deny --locked --workspace check` | advisories, bans, licenses, sources ok |
| `cargo audit` | exit 0 |

**New tests:**
- `tests/common/schema.rs`: takes a database filled through the library
  back to version 7 and checks that its schema text equals what migrations
  0001-0007 produce.
- `tests/migration_0008.rs` (6), on 8 accounts in hosts of 5 and 3, a
  committed and a staged file, an account checkpoint, and a mark of 13
  above the highest id 8:
  - every row of every version 7 table, the mark, and every index and
    trigger text are identical; the `accounts` text differs only in the
    backend CHECK; the old rules still refuse; the next id is 14;
  - content written before the migration reads back;
  - the new CHECKs, uniqueness rules, and triggers refuse broken rows;
  - the script applied but not recorded: the real binary runs it again;
  - a failing statement at three points of the script changes nothing;
  - an orphan reference makes `MetadataStore::open` fail with the database
    unchanged, and opening works after the repair.
- `tests/http_tls.rs`: a version 7 checkpoint is restored by the binary,
  served by the binary, and its file read through `/dav`.
- The `src/metadata.rs` unit test also checks that foreign keys are on
  again on the writer connection.

**Mutation check.** 29 mutants of the migration script (each guard, drop,
restore, trigger, CHECK, and uniqueness rule). The first run of 28 left
one alive, the `COALESCE` for a database without accounts; a test was
added, and the rerun killed it together with one further mutant. **All
killed.** A mutant counts as killed when any of the focused tests fails.

**CI:** run 50054090333 of `16e9ae9` (pull request #17) passed every job; 368
tests passed on each of `ubuntu-latest` and `windows-latest`.

**Not run:** Windows outside CI; the rclone mount tests (no rclone configured in this
run); a process killed in the middle of the
script (the failure tests close the connection instead).

## M4-0a follow-up - G1 in localdisk, G4 check, late-consistency fixture, startup binary (2026-12-16)

**Scope.** On the owner's request, after comparing this M4-0a with a
second implementation on the branch `m4-0a-sdk-codex` (`83cf961`), three
of its ideas were carried over and adapted to this code base. Committed
in `397780a` and pushed at the owner's request.

**Environment:** Ubuntu 24.04.5 x86_64 in WSL2 (kernel
6.18.58.1-microsoft-standard-WSL2), rustc 1.100.1.

**Code changed:**
- **`src/hosts/localdisk.rs` (G1):** `io_error` no longer maps a missing
  path to `NotFound`. `LocalDisk::object_result` reports `NotFound` for a
  missing object only after `check` confirms the `objects` directory, for
  `head`, `get`, and `delete`. Before, a vanished `objects` directory (an
  unmounted disk) made all three report `NotFound`, which the pool's
  cleanup records as removed. A put whose link target directory is gone is
  now `Io` instead of `NotFound` (both are final under G2).
- **`backend/src/contract.rs`:** `contract::settled_put_absence(backend)`
  checks G4 on a backend that claims it and whose next put the caller has
  armed to fail with `UnknownOutcome` without storing: `head` finds
  nothing, and a retry stores its own bytes (no late `AlreadyExists`).
- **`tests/common/consistency.rs` (new):** `SimulatedConsistency` withholds
  the G3 and G5 claims it is given: each new object misses its first read,
  and the first listing after each change is stale and empty. Both settle.
- **`tests/plugin_startup.rs` (new, `harness = false`):** a synthetic
  deployment that runs the real `cli::run` as a child process per case.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets [--all-features] -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **361 passed, 0 failed, 33 ignored** (M4-0a: 359), plus `plugin_startup`: 5 of 5 cases |
| `cargo deny --locked --workspace check` | advisories, bans, licenses, sources ok |
| `cargo audit` | exit 0 |

**New and changed tests:**
- `tests/backend.rs`:
  - `damaged_or_missing_storage_is_never_reported_as_good_data` gains:
    `head`, `get`, `delete`, and `put` with the `objects` directory gone
    are `Io`; with a file in its place they are errors other than
    `NotFound`; with it back, the missing object is `NotFound` again.
  - `the_fault_wrapper_without_faults_meets_the_contract` also runs
    `settled_put_absence` with `fail_puts_before_store(1)`.
  - `the_g4_check_catches_a_late_publication_and_needs_its_claim`: two
    broken backends (an ambiguous put published at the next put, and one
    published at once) and a backend without the claim.
  - `the_suite_waits_for_delayed_reads_and_stale_listings`: the wrapper is
    late as configured, then `contract::run` passes on it with G3 off, G5
    off, and both off.
- `tests/plugin_startup.rs`: a duplicate id, an external `localdisk`, a
  single-label external id, two errors at once (both listed), each exit 2
  with "nothing was started" and an empty state directory; a valid set
  exits 0 and creates the metadata database.

**Mutation check.** 8 mutants, each applied by a throwaway script and
restored, with a separate target directory. The first round did not tell
a compile error from a failing test; its one doubtful mutant (the command
line) was replaced, and the rerun checked that each mutant compiles:
- localdisk: `object_result` without the account check, and mapping every
  error to `NotFound`;
- the G4 check without its `head` step, and ignoring the claim;
- the wrapper never delaying reads, and never stale;
- the command line skipping the set check, and printing only the first
  error.
- **First run:** two survived (every error as `NotFound`; the G4 check
  without `head`). Both were missing tests: the file-in-place case and
  the published-at-once backend. **Rerun: all killed.**

**CI (owner report, 2026-12-16):** the run of `397780a` passed every job:
fmt, clippy (workspace and the SDK alone), and the workspace tests on
`ubuntu-latest` and `windows-latest`, and deny on Linux. This is also the
first CI and Windows result for M4-0a (`1619d9f`).

**Not run:** native Windows outside CI; the rclone mount tests (no rclone
configured in this run).

## M4-0a - backend SDK and composition (2026-12-10)

**Scope.** ADR 0012 section 18, M4-0a, on the owner's "yes" to starting
it. The design is in ADR 0012; the differences from its illustrative
shapes are listed there under "M4-0a as implemented". Committed and
pushed at the owner's request after these checks.

**Environment:** Arch Linux x86_64, kernel 7.3.7-arch1-1, rustc 1.100.1,
cargo-deny 0.22.3, cargo-audit 0.23.0.

**Code changed:**
- **Workspace:** `Cargo.toml` gains `[workspace] members = ["backend"]` and
  depends on the SDK (with `contract` for tests only). `Cargo.lock` gains
  only the `cloude_pool_backend` package; no external crate was added.
- **`backend/` (new), the SDK `cloude_pool_backend`:**
  - `src/backend.rs`, moved from `src/hosts/backend.rs`:
    - `ListCursor::new`/`as_str` and public `check_range`/`check_list_limit`
      (F2);
    - `#[non_exhaustive]` on `BackendError`, `Capabilities`, and `Quota`,
      with constructors (F3);
    - `read_after_write` and `settled_put_absence` (G3, G4);
    - `put_needs_reconciliation`, and `is_retryable` as an exhaustive
      match;
    - `STREAM_BUFFER`, moved from localdisk.
  - `src/plugin.rs`: `PluginInfo`, `Field`, `FieldKind`, `FieldRole`,
    `AccountConfig`, `check_fields`, `Settings`, `ValidConfig`,
    `OpenRequest`, `OpenError`, and `BackendPlugin`.
  - `src/contract.rs` (feature `contract`): `contract::run`.
  - `src/lib.rs`: the contract text with G1-G6.
- **`src/plugins.rs` (new):** `PluginSet` and `check_plugin_id`.
- **`src/cli.rs`:** moved from `src/main.rs`, with `run(plugins)` and
  `run_args(plugins, args)`. It refuses a set with id errors before
  anything else, and `serve` opens accounts through the set.
  `src/main.rs` is now one call.
- **`src/hosts/localdisk.rs`:**
  - claims G3-G5;
  - an error after the hard link is `UnknownOutcome` (F13), with a
    `#[cfg(test)]` hook;
  - `LocalDiskPlugin` and `LOCALDISK`, the built-in plugin.
- **`src/hosts/faulty.rs`:** `Faults::set_capabilities` and
  `Faults::report_existing_after_store`.
- **`src/hosts/registry.rs`:**
  - `AccountBackend::plugin_id` and `stored_parts`;
  - `RegistryError::PluginMissing` and `Open`.
- **`src/storage/pool/mod.rs`:** `BackendSet::open(registry, plugins)`;
  `open_localdisk` calls it with the built-ins.
- **`src/storage/pool/write.rs`:** `put_shard` classifies put errors with
  `put_needs_reconciliation`, and retries an unfound ambiguous put only
  under `settled_put_absence` (F12).
- **`src/backup/mod.rs`:** `put_envelope` reads back after any error that
  needs reconciliation.
- **CI:** `.github/workflows/rust.yml` runs clippy, test, and deny with
  `--workspace`, plus clippy on the SDK alone.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` (no features) | clean |
| `cargo clippy --locked -p cloude_pool_backend --all-targets --all-features -- -D warnings` | clean |
| `cargo test --locked --workspace --all-targets` | **359 passed, 0 failed, 33 ignored** (M3-5: 338 and 33). The 21 new tests: 5 SDK unit tests, 2 core unit tests, 7 in `tests/plugins.rs`, 5 more in `tests/backend.rs`, 2 in `tests/pool.rs`. One `src/main.rs` unit-test module moved into the library unchanged. |
| `cargo deny --locked --workspace check` | advisories, bans, licenses, sources ok (exit 0) |
| `cargo audit` | exit 0 (1640 advisories, 252 crates) |

**New tests:**
- **SDK unit tests** (`backend/src/`):
  - the classification of every `BackendError` for retry and
    reconciliation;
  - the constructors claim no guarantee;
  - the descriptor checks (canonical values, every error by key, the
    integer grammar);
  - the `PluginInfo` and `Field` builders.
- **`tests/backend.rs`:**
  - the suite on localdisk, on the fault wrapper (claims pass through),
    and on the wrapper claiming no guarantee;
  - localdisk's claims;
  - the localdisk-only checks: exact usage, listing order and page count;
  - **twelve broken backends**, each caught by the suite with its own
    message:
    - a wrong head length or put reply;
    - overwriting;
    - a short body reported as `Io`;
    - oversized read buffers or sink writes;
    - lazy delete;
    - absence reported as an outage;
    - oversized pages;
    - false read-after-write;
    - a false consistent listing;
    - a dropped put that publishes its partial body;
  - the suite's preconditions: an empty account, and one fitting a 1 MiB
    object.
- **`tests/plugins.rs` (new):**
  - the built-in set and localdisk's descriptor;
  - invalid and duplicate ids, including an external plugin taking
    `localdisk`;
  - `cli::run_args` refusing an invalid set (exit 2) before touching the
    state directory, for the default command, `--help`, and `serve`;
  - localdisk validation;
  - registry configurations match what validation produces;
  - an account opened by the plugin passes the suite with its settings;
  - `open` refusals (layout, unknown or invalid setting, size 0, missing
    root).
- **`tests/pool.rs`:**
  - `an_unfound_ambiguous_upload_is_retried_only_under_settled_absence`
    (ADR 0012 acceptance: G5 without G4 leaves the shard `planned`);
  - `an_upload_reported_as_already_existing_is_reconciled`, with the new
    fault `Faults::report_existing_after_store`.
- **`src/hosts/localdisk.rs`:** `a_failure_after_publication_is_an_unknown_outcome`
  (F13).
- **`src/plugins.rs`:** `the_id_grammar_is_enforced`.

**Existing tests that changed beyond imports:**
- `tests/placement.rs` builds `Quota` and `Capabilities` with
  constructors;
- `tests/backend.rs`'s `contract` function became the SDK suite. Its
  exact-quota and listing-order checks, which are localdisk properties
  (F7), moved into a localdisk test;
- `tests/log_sites.rs` exempts `src/cli.rs`, as it exempted `src/main.rs`.

**Mutation check.** 55 mutants, applied one at a time by a throwaway
script; each ran focused tests, and every file was restored afterwards:
- **What was mutated:**
  - the SDK's error classification, constructors, and list limit;
  - the descriptor checks;
  - each check of the contract suite;
  - `put_shard`'s G2 and G4 conditions;
  - the backup envelope;
  - the F13 mapping;
  - localdisk's claims;
  - the fault wrapper's claims;
  - the plugin set and id grammar;
  - the command line's set check;
  - localdisk's `validate`, `open`, and `stored_parts`.
- **First run: 48 killed, 7 survived.** Each survivor was a missing test,
  not an equivalent mutant:
  - `get_u64` parsing with Rust's `parse`, which accepts `+5`: an SDK unit
    test;
  - the sink-write bound, the G5 claim, and the put-reply length in the
    suite: three more broken backends;
  - `put_shard` treating `AlreadyExists` as final: the new pool test;
  - localdisk `open` accepting `root` as a setting: an open-refusal case;
  - `open` ignoring `max_objects`: the opened-account test sets it.
- **Rerun of the seven:** all killed. **Result: 55 of 55 killed.**

**Not run:**
- CI and Windows: not available when this was written; covered later by
  the CI run of `397780a` (see the follow-up section above);
- the rclone mount tests (no rclone on this machine; the 29 cases are
  ignored; `serve` now opens accounts through the plugin set, which the
  DAV, auth, and TLS binary tests exercise);
- a deployment crate outside this repository (M7).

## M3 gate - accepted by the owner (2026-12-10)

The owner accepted the M3 gate as is, after an explanation of each
criterion and its evidence:
- M3-1: range reads, time to first byte, bounded read-ahead;
- M3-3: DAV-1 to DAV-5;
- M3-4 and M3-5:
  - rclone on Linux (16 cases) and on Windows 11 with WinFsp against the
    server in WSL2 (13 cases);
  - the server suite on Linux and natively on Windows (338 passed each).

**Accepted as documented limits:**
- Windows applications are not told about refused commits or deletes;
- refused uploads stay pending in rclone;
- a revoked device's cache stays readable;
- the cleanup guard is built for rclone;
- a slow-drip client can hold a connection;
- staged uploads of dropped requests are cleaned up only at the next
  start.

**Not covered:**
- a mount against a server running on Windows;
- other WebDAV clients;
- aarch64;
- real providers (M8).

**Known loose ends:**
- one unexplained failure of the Linux lock mount test (not seen in four
  later runs);
- the rare rclone hang after an unmount (M3-4).

## M3-5 - the server's tests on Windows (2026-12-10)

**The run (owner).** On the Windows host, from PowerShell in the WSL
checkout:

```
cargo test --target x86_64-pc-windows-msvc --target-dir <a Windows folder>
```

The output was pasted into the session.

**Result:** **338 passed, 0 failed, 4 ignored.** The ignored tests are the
helper processes of the crash and lock tests and the fixture writer. All
the M3-5 tests passed:
- the `StallGuard` and `BodyReader` unit tests and the pin combination;
- `if_header_etag_conditions_hold_at_commit_too`;
- the four loopback stall tests;
- `pinned_delete_and_move_fail_if_the_node_changed_in_between`;
- `a_pinned_copy_fails_early_or_copies_the_pinned_version`.

`tests/mount.rs` compiles to no tests on Windows, so the 29 mount cases do
not appear.

**How it differed from the Linux checks:**
- `--locked` and `--all-targets` were not passed;
- fmt, clippy, and deny did not run on Windows.

**Windows mount client.** Run by the agent afterwards, from WSL2 as in
M3-4:

```
CLOUDE_POOL_RCLONE=... CLOUDE_POOL_RCLONE_WINDOWS=... \
  cargo test --locked --test mount -- --ignored --test-threads 1 windows::
```

- **Result: 13 passed** (296 s).
- **rclone.exe:** the M3-4 copy in
  `%LOCALAPPDATA%\cloude_pool-test\rclone-v1.76.0\`, file date
  2026-12-09.
  - The SHA-256 recorded in M3-4 is the release archive's, so the
    extracted rclone.exe cannot be checked against it. The file has not
    changed since the download.

**Still not run:**
- a mount against a server running on Windows;
- a Windows counterpart of the idle-mount case.

## M3-5 - atomic DAV preconditions and stall limits (2026-12-10)

**Scope.** The owner approved the plan
(`docs/plans/m3-5-preconditions-and-timeouts.md`) and its defaults. Design
and results are in ADR 0011 section 5. Nothing is committed.

**Environment:** WSL2 on Windows, kernel 5.15.167.4-microsoft-standard-WSL2,
Linux x86_64, rustc 1.100.1, rclone v1.76.0 (the M3-4 download, already
on disk).

**Code changed:**
- `src/namespace/mod.rs`: `NodePin`, `delete_checked`, `move_node_checked`,
  and the pin in `copy_snapshot_in`;
- `src/storage/pool/copy.rs`: `copy_checked`;
- `src/http/dav/mod.rs`: pins from `If-Match` and `If`, `DavOptions` limits,
  408 and the busy 503, the XML body idle limit;
- `src/http/dav/body.rs`: the idle timer in `BodyReader`;
- `src/http/stall.rs` (new) and `src/http/server.rs`:
  `Limits::write_stall`;
- `Cargo.toml`: tokio's `test-util` feature for tests only. `Cargo.lock`
  is unchanged and no crate was added.
- Tests in `tests/namespace.rs`, `tests/pool.rs`, `tests/dav.rs`,
  `tests/mount.rs`, and unit tests.

**Results:**

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --all-targets -- -D warnings` | clean |
| `cargo test --locked --all-targets` | **338 passed, 0 failed, 33 ignored**. M3-4 had 325 and 32; the 13 new tests are 6 unit tests, 5 DAV tests, 1 namespace test, and 1 pool test; the new ignored test is the mount case. |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok |
| `CLOUDE_POOL_RCLONE=... cargo test --locked --test mount -- --ignored --test-threads 2 --skip windows::` | **16 passed**, twice (about 99 s each), the second time on the final code |
| the new mount case alone | passed (43 s: 40 s idle, then a read and an upload) |

**One unexplained mount failure.**
- **When:** a first full run without `--skip windows::`.
- **What failed:** the 13 Windows cases (expected: there is no
  `CLOUDE_POOL_RCLONE_WINDOWS` here), and one Linux case,
  `a_lock_from_another_client_holds_uploads_back_until_released`.
- **Its message** was not captured.
- **Since then:** it passed twice alone and in both full Linux runs.
- **Cause:** whether it is load from the failing Windows cases, a flake,
  or related to M3-5 is not known.

**Mutation checks** (each change was made temporarily and then undone):
- **Pin checks removed** in `delete_checked` and `copy_snapshot_in`: the
  namespace and pool pin tests fail.
- **The PUT `If` pin removed:** the DAV test
  `if_header_etag_conditions_hold_at_commit_too` fails (a PUT conditional
  on a stale tag was committed).
- **Write limit set to 1 h:** `on_the_wire_a_download_nobody_reads_frees_its_slot`
  fails after 22 s (the slot stays held).
- **Reads timed at the socket as well:** `on_the_wire_a_long_copy_is_not_cut_off`
  still passed.
  - A trace showed a read pending for most of the 1.6 s COPY, and hyper
    did not poll it again when the timer fired.
  - So that test documents behavior; it does not detect a read timer.
  - ADR 0011 section 5 and `src/http/stall.rs` state this.

**Verified elsewhere:**
- **hyper 1.13.1:** `poll_read_head` starts `header_read_timeout` for
  each request head, including on a kept-alive connection;
  `poll_read_keep_alive` → `mid_message_detect_eof` reads during a request.
- **rclone:** `rclone help flags` gives `--timeout` "IO idle timeout
  (default 5m0s)".

**Not run:**
- `cargo audit`;
- the 13 Windows mount cases (run afterwards: see the section above);
- CI;
- a mount against a server on Windows;
- aarch64.

## Hoster plugin concept, ADR 0012 revision 2 (2026-12-10)

This revision answers an independent review of `src/` and `migrations/`.
It changed documentation only: no Rust code, migration, dependency,
`Cargo.lock`, CI, or `deny.toml`. The M3 gate is still the owner's.

**Changed:**
- ADR 0012, rewritten as revision 2:
  - findings F10-F14;
  - outcome guarantees G1-G6;
  - storage and provider identity;
  - the migration 0008 procedure and evidence;
  - account backends at runtime;
  - the credential lifecycle;
  - startup recovery;
  - slices, acceptance criteria, and decisions D5-D6.
- Notes in ADR 0005 and 0008.
- Updated: `CLAUDE.md`, `docs/handoff.md`, `docs/roadmap.md` (M4-0a/b,
  M6), `docs/concept.md`, `docs/failure-handling.md`,
  `docs/requirements.md` (U14), `docs/architecture.md`,
  `docs/rust-implementation.md`, `docs/namespace-and-mirrors.md`,
  `.claude/rules/hosts.md`, and `.claude/rules/rust.md`.

**Review points checked against the code:**
- **Referencing tables (point 1).**
  - Foreign keys to `accounts`: `account_capacity`,
    `capacity_reservations`, `shard_objects`, `backup_accounts`, and
    `checkpoint_copies`.
  - `shard_objects_insert_rules` is the only trigger elsewhere that
    queries `accounts`; there are no views.
  - `MetadataStore::open` runs `MIGRATOR` on the single writer with
    `foreign_keys(true)` and closes the writer on error.
  - In SQLx 0.9.1, `-- no-transaction` skips the migration transaction,
    and the `_sqlx_migrations` row is inserted after the script
    (`sqlx-sqlite-0.9.1/src/migrate.rs`).
- **Static backend set (point 2).** `BackendSet` is filled once and moved
  into `Pool`; `Backups` takes its own copy. Placement reads `lifecycle`
  from the database at each write; disabled accounts are opened and read.
- **Consistency (point 3):**
  - `put_shard` retries after `head` → `NotFound` only if
    `consistent_listing`;
  - every other put error becomes `Absent`;
  - pool cleanup and backup cleanup treat delete → `NotFound` as removed;
  - no timeout wraps any backend call in `src/storage` or `src/backup`.
- **New finding F13.** `LocalDisk::put_inner` fsyncs the directory after
  the hard link and returns `Io` if that fails, for an object that
  exists.

**Migration 0008 experiment.**
- **Setup:**
  - a temporary integration test, `tests/zz_probe_0008.rs`, created and
    deleted in this session; the tree has no trace of it;
  - candidate scripts in the session scratch directory;
  - the locked SQLx 0.9.1 and the bundled **SQLite 3.54.1**;
  - the runtime `Migrator` with the writer options of `src/metadata.rs`;
  - a database built through the library and migrations 0001-0007:
    - 8 accounts on hosts of 5 and 3, with capacity observations;
    - a committed 1.5 MB file and a staged file;
    - a backup account and a checkpoint copy;
    - an AUTOINCREMENT high-water mark of 13 with maximum id 8.

| Candidate | Result |
|---|---|
| Transactional, `PRAGMA foreign_keys = OFF` | `FOREIGN KEY constraint failed`; unchanged; version 8 not recorded |
| `-- no-transaction`, foreign keys off, trigger kept | `error in trigger shard_objects_insert_rules: no such table: main.accounts`; unchanged |
| `-- no-transaction` with `legacy_alter_table` | Applied; `seq` 13 → 8 (rejected) |
| Final procedure with a failing statement after the drop | Failed; unchanged after the writer closed; version 8 not recorded |
| Final procedure with an orphan `backup_accounts` row | Guard failed (`CHECK constraint failed: violations = 0`); rolled back |
| Final procedure | Applied (details below) |

Details of the successful run:
- account rows and child counts (8, 3, 8, 1, 1) identical;
- `seq` 13 kept;
- `foreign_key_check` empty, `integrity_check` ok, `foreign_keys` back on;
- every index and trigger text identical;
- a second run of the script succeeded with no change;
- the triggers, foreign keys, and new CHECKs refused:
  - a shard row on another host's account (host rule);
  - an account delete and a root change;
  - a missing host;
  - `Bad Id`, a single-label id, and a plugin account with a root;
- a new plugin account got id 14.

Deferred foreign keys (`PRAGMA defer_foreign_keys`) in a normal
transaction failed at COMMIT with "FOREIGN KEY constraint failed". That
was checked only with Python's SQLite 3.45.1 on a two-table model.

**Not run:**
- fmt, clippy, the full test suite, deny, and audit (no code changed; the
  probe compiled and passed against the unchanged library);
- the migration through `MetadataStore::open` or the binary;
- restore from a pre-0008 checkpoint;
- Windows (all left for M4-0b);
- no plugin, SDK, or deployment code exists, and no provider was
  contacted.

## Hoster plugin concept revision, ADR 0012 (2026-12-09)

This is a documentation-only revision on top of `46481b1`. It changed no
Rust code, migration, storage format, dependency, `Cargo.lock`, CI
workflow, or `deny.toml`. The M3 gate is still the owner's to accept.

**Changed:**
- New: ADR 0012.
- Supersession notes in ADR 0002, 0005, and 0008.
- Updated: `CLAUDE.md`, `README.md`, `docs/concept.md`,
  `docs/architecture.md`, `docs/requirements.md` (U11-U14),
  `docs/roadmap.md` (M4-0a/M4-0b, M4-M9 additions),
  `docs/rust-implementation.md`, `docs/handoff.md`,
  `docs/failure-handling.md`, `docs/namespace-and-mirrors.md`,
  `docs/provider-probe.md`, `docs/access-and-mounting.md`, and
  `docs/claude-code.md`.
- Updated Claude files: `.claude/rules/hosts.md`, `.claude/rules/rust.md`,
  and the `pool-change` skill (`SKILL.md`, `references/provider-work.md`,
  and evals 6 and 8 plus a new eval 13).

**Outdated statements corrected along the way:**
- `docs/concept.md` claimed only M1a existed.
- The README said "there is no network service yet" and suggested an M1b
  start prompt.
- `docs/architecture.md` gave its status as of M2-2.
- `docs/rust-implementation.md` called the Windows TLS build untested and
  the BSD-3-Clause allowance crate-scoped.
- `docs/claude-code.md` named M3-2 as the next step.
- The skill's status said "M1a through M3-1".

Left as is: the `src/lib.rs` doc comment ("There is no WebDAV") is code
and waits for the next code slice.

**Code read for the design (findings in ADR 0012 section 3):**
`src/hosts/{backend,registry,localdisk,mod}.rs`, migration 0002 and the
account references in 0003-0005, `src/storage/pool/{mod,write,read}.rs`,
`src/backup/{mod,restore}.rs`, `src/main.rs` (serve and add-local-account),
`src/http/tls.rs`, and `tests/backend.rs`.

**Cargo behavior checked with throwaway crates.** The crates were in the
session scratch directory, outside the repository, with no third-party
code. They used the system cargo 1.92.0, not the project's pinned 1.100.1,
and ran offline or with crates.io replaced by an empty local directory
source.

| Case | Observed |
|---|---|
| Plugin requires SDK `^0.2`, deployment supplies 0.1.3 by `[patch.crates-io]` | Resolution error: `failed to select a version for the requirement zz_pool_sdk = "^0.2"`, naming the plugin |
| Core and plugin get different SDK copies | `E0277 the trait bound P: Plugin is not satisfied` and `note: there are multiple different versions of crate zz_pool_sdk in the dependency graph` |
| Unpublished SDK name supplied by `[patch.crates-io]` (path) | Builds and runs; one SDK entry in `Cargo.lock` |
| Core by `git rev = X` (local `file://` repository) and SDK patched from the same repository and rev | Builds and runs; one SDK entry, source `git+file://...?rev=X` |
| Plugin dependency not registered, with `#![deny(unused_crate_dependencies)]` | `extern crate zz_plug is unused in crate zz_deploy`: build fails |

**Not run:**
- `cargo fmt`, `clippy`, `test`, `deny`, and `audit`. No code or
  dependency changed, so the M3-4 results above still describe the code.
- The cases above on rustc 1.100.1 or on Windows.
- Any plugin, SDK crate, migration 0008, or deployment crate: none exists.
- No external plugin code was downloaded, and no provider was contacted.

## M3-4 - CI run of `e5ce75f` (2026-12-09)

Reported by the owner from GitHub Actions: the run for `e5ce75f` passed every
job in about 17 minutes. Per `.github/workflows/rust.yml` that is, on
`ubuntu-latest` and `windows-latest`, `cargo fmt --all -- --check`,
`cargo clippy --locked --all-targets -- -D warnings`, and
`cargo test --locked --all-targets`, plus `cargo deny --locked check` on
Linux. It is the first clippy run on Windows and the first test run from a
checkout made on Windows (`actions/checkout`, with `.gitattributes`). The
agent did not see the job logs (`gh` is not installed); the mount tests
are ignored there (no rclone). `cargo audit` has still only run on Linux.

## M3-4 - the server's tests on Windows (2026-12-09)

Run by the owner on the Windows 11 Pro host of the WSL2 machine,
natively: `cargo test --target x86_64-pc-windows-msvc --target-dir <a
folder on C:>`, started in PowerShell in the WSL checkout
(`\\wsl.localhost\Ubuntu\...`). It ran the working tree of the M3-4 records
below, with toolchain 1.100.1 from `rust-toolchain.toml`. The build took
5 min 1 s, including aws-lc-sys and the bundled SQLite with MSVC. The
lockfile was unchanged, although the run did not pass `--locked`.

| Check | Result |
|---|---|
| `cargo test` (lib, bin, every test target, doc tests) | **325 passed, 0 failed**; 4 ignored (the helper processes of the crash, delete, and state-lock tests) |
| Compiler warnings for `cloude_pool` | none shown (the `unused_mut` that failed CI on `8f6ff9a` is gone) |
| `tests/mount.rs` | 0 tests: Linux-only by `cfg` |

These ran on Windows for the first time:
- process kills (`tests/pool_crash.rs`, `tests/delete_failures.rs`);
- the state lock held by a second process;
- the binary serving HTTPS (`tests/http_tls.rs`; on Windows without
  SIGTERM);
- SQLite and the local accounts on NTFS.

**Not run on Windows:**
- `cargo fmt`, `cargo clippy -D warnings`, deny, and audit (CI later ran
  fmt and clippy on Windows; see the record above);
- a checkout made on Windows. This run used the WSL checkout's LF files
  (CI's Windows checkout later passed the tests; see the record above);
- a mount against a server running on Windows. The Windows client tests
  used the server in WSL2.

## M3-4 - Windows client and lingering close (2026-12-09)

Change:
- `tests/mount/windows.rs` (new, a module of `tests/mount.rs`): 13 gate
  tests with rclone.exe and WinFsp on the Windows host, driven from WSL2
  through `powershell.exe`, against the in-process server in WSL2. They are
  ignored unless `CLOUDE_POOL_RCLONE_WINDOWS` names rclone.exe.
  - Credentials reach rclone.exe through `WSLENV`.
  - It is stopped through its authenticated remote control (`core/quit`,
    a random password from `/dev/urandom`, loopback).
- `src/http/linger.rs` (new): a lingering close after an authenticated
  refusal of an upload, bounded at 30 s in total and 5 s without data. The
  PUT handler (`put` now wraps `put_from`) and the guard's read-only
  refusal use it. Not used when the client still waits for `100 Continue`,
  or for unauthenticated requests. `BodyReader` records whether it was
  polled and whether the body ended.
- `tests/mount.rs`: when rclone does not exit after an unmount, the report
  lists the processes still referring to the mount.
- Docs: ADR 0011 (status, section 4 Windows client and lingering close),
  access-and-mounting section 6 (Windows notes), handoff, CLAUDE.md,
  README, roadmap, requirements, architecture, rust-implementation.

Platform: the server on Linux x86_64, WSL2 (Ubuntu 24.04.5, kernel
5.15.167.4-microsoft-standard-WSL2), rustc 1.100.1. The client on the host,
Windows 11 Pro (10.0.26300), with WinFsp (installed by the owner) and
rclone v1.76.0 windows-amd64. rclone came from downloads.rclone.org into
`%LOCALAPPDATA%\cloude_pool-test\rclone-v1.76.0\`; its SHA-256
(`8b4fd273...4f21a1dc`) matched both rclone.org's and the GitHub release's
`SHA256SUMS`. The connection goes through WSL2's localhost forwarding. No
schema change.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **325 passed, 0 failed**; 32 ignored (4 earlier, 28 mount tests) |
| Windows client tests alone, one at a time | **13 passed** (about 270 s) |
| All 28 mount tests, two at a time | 28 passed in 4 of 5 runs, the last on the final code; the first lost 2 Linux tests to the unmount hang below |
| Linux mount tests alone, three at a time | 15 passed in each of 4 runs |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok |
| `cargo audit` | No vulnerabilities in 251 crates (exit 0; 1,629 advisories loaded) |
| Mutation checks (11 deliberate breaks of the lingering close) | 11 caught; each mutant was also checked to compile |

Found by the Windows client:
- **A server defect, now fixed:** an upload refused before its body was
  read was answered and the connection closed with the body unread. That
  is a TCP reset, which can lose the answer.
  - rclone.exe never saw the 507 and hung (3 of 3 runs before the fix).
  - curl on Linux loopback, without `Expect`, got "Broken pipe" instead of
    the 507 in one of two tries.
  - With the lingering close, the Windows refused-overwrite test passes.
- **Test mistakes, fixed:**
  - a remount read the first mount's remote-control port from the reused
    log;
  - PowerShell passes `$null` as `""` to `File.Replace`;
  - the read-only test renamed a file it had just deleted locally;
  - revoking before rclone's post-upload metadata request made rclone
    count a committed upload as failed;
  - .NET's `File.Move` refuses a case-only rename itself.
- **Behavior recorded in the tests** (ADR 0011 section 4):
  - without a cache, close does not wait for the commit, and a refused
    commit is not reported;
  - a refused delete looks done;
  - a case-only rename is refused by the mount;
  - typed full-width names are stored with `‛`, and Linux-encoded names
    show with Private Use Area characters;
  - a revoked mount refuses cached files, but their plaintext stays in the
    cache folder.

The rare Linux unmount hang recurred once, in the first mixed run: two
Linux mounts hung at the same moment (the lock and read-only tests). The
goroutine dump shows rclone's FUSE loop still in `read()` on `/dev/fuse`
after a successful `fusermount3 -u`. `/` is a private mount on this
machine. Unexplained; see ADR 0011 section 4.

**New tests:**
- `src/http/linger.rs`, 4 unit tests:
  - the rest of a body is read to its end;
  - a stalled body is given up after the idle time;
  - a slow body is given up after the total time;
  - `Expect: 100-continue` is respected.
- `tests/dav.rs`: `refused_uploads_read_the_rest_of_the_body_before_answering`
  covers these refusals:
  - 409 spelling, 403 read-only, and 507 too large, each with and without
    `Expect`;
  - 401, which is not read;
  - 400 for an over-long body, read on even with `Expect` since reading had
    begun.
- `tests/mount/windows.rs`, 13 Windows client gate tests (ADR 0011
  section 4).

**Mutations (11):**
- PUT: no drain, `Expect` ignored, "polled" ignored, drain only on success,
  draining an ended body.
- Guard: no drain.
- `refuse`: `Expect` ignored.
- Bounds: no idle bound, no total bound.
- `Expect` compared case-sensitively.
- `BodyReader` never marked as polled.

**Not run:**
- the server on Windows (CI, once pushed);
- the Windows client against a server on another machine, and Explorer or
  Office driving the mount (the tests use PowerShell and .NET calls);
- Windows' own WebDAV client;
- aarch64.

## M3-4 - rclone mounts, Linux part (2026-12-09)

Change:
- `tests/mount.rs` (new): 15 gate tests with real `rclone mount` (FUSE)
  against the server in the test process over loopback TLS; ignored unless
  `CLOUDE_POOL_RCLONE` names an rclone binary (ADR 0011 section 4).
- Names (owner decision): a change that names an existing entry in another
  case is refused with 409 (`NamespaceError::SpellingConflict`,
  `Name::spelled_as`, `resolve_spelled`, `Namespace::check_write_spelling`).
  This covers commit, create-directory, MOVE source and destination, COPY
  destination, and DELETE, plus an early check before a PUT's upload. It
  amends ADR 0003 section 3; reads stay case-insensitive.
- `src/http/dav/failed.rs` (new, owner decision): after a failed or cut-off
  PUT, the same credential's DELETE of that path is refused (409) for 30 s
  while the version the PUT tried to replace is current. This guards against
  rclone's cleanup DELETE. The record is in memory, bounded to 4096 entries.
- `cloude_pool add-local-account` (owner decision): a local folder as a
  simulated account of a host (created on first use). `--quota-bytes` is
  required; object limits default to 1,000,000 objects of at most 1 GiB.
  Placement refuses accounts with unknown limits, which the first version
  of the command left unknown; its test found that.
- Windows CI build fixes (`8f6ff9a` failed on `windows-latest` at
  `unused_mut`):
  - `src/http/tls.rs`: `mut` allowed where only Unix sets a mode;
  - `tests/http_tls.rs`: the log test expects `stopped` only where SIGTERM
    exists;
  - `.gitattributes`: `* text=auto eol=lf`, so sqlx migration checksums do
    not change with a CRLF checkout. All tracked text files were LF
    already.
- `Cargo.lock`: serde, serde_core, serde_derive 1.0.229 to 1.0.230
  (1.0.229 was yanked; `cargo deny` failed on it).
- Docs: ADR 0011 (status, M3-4 decisions, section 4), ADR 0003 (naming
  amendment), access-and-mounting sections 6-7 (documented setup, why,
  matrix status), roadmap, requirements, architecture, README, CLAUDE.md,
  handoff.

Platform: Linux x86_64, WSL2 (Ubuntu 24.04.5, kernel
5.15.167.4-microsoft-standard-WSL2), rustc 1.100.1, FUSE via `/dev/fuse` and
fusermount3. Back on the WSL2 machine after M3-2/M3-3 on Arch Linux. rclone
v1.76.0 linux-amd64, downloaded from downloads.rclone.org into
`~/.local/opt/rclone-v1.76.0/`. Its SHA-256 (`b00f00b3...2133e46df7`)
matched both rclone.org's and the GitHub release's `SHA256SUMS`. No schema
change.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **320 passed, 0 failed**; 19 ignored (the 4 earlier ones and the 15 mount tests) |
| `CLOUDE_POOL_RCLONE=... cargo test --test mount -- --ignored --test-threads 2` | **15 passed** in each of the last three full runs (about 80 s each), the last on the final code |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok after the serde update; duplicate warnings unchanged |
| `cargo audit` | No vulnerabilities in 251 crates (exit 0; 1,629 advisories loaded) |
| Mutation checks (24 deliberate breaks) | 24 caught; each mutant was also checked to compile, so none counted as caught for a build error |

Earlier full mount runs failed on test mistakes, which were fixed:
- a filter that dropped the `--dir-cache-time` value;
- `std::fs::write` ignoring `close()` errors;
- log lines that exist only at debug level;
- a fresh obscured password per mount, which changed rclone's cache folder.

They also failed on the two server problems now fixed: the case-variant
replace and delete, and the cleanup DELETE.

One run showed rclone not exiting within 30 s of an unmount, in the lock
test, after its upload had succeeded. That was one of five parallel full
runs. It did not recur in the two full runs after it or in four single
runs of that test. The harness now records a goroutine dump if it happens
again. Unexplained.

**New tests (7, plus the 15 mount tests):**
- `tests/namespace.rs`: `writes_must_spell_existing_names_as_stored`
  (commit, parents, create-directory, move destination and source, delete;
  NFD variant accepted; case-only rename).
- `tests/dav.rs`:
  - `changes_naming_an_entry_in_another_case_are_refused`, including a PUT
    refused before its failing body is read;
  - `a_failed_upload_keeps_its_version_from_the_cleanup_delete`, with five
    cases: refused, cleared by success, version changed, other credential,
    handler dropped mid-body; also the window and new files.
- `src/http/dav/failed.rs`, 2 unit tests: the window edge, keys, clearing;
  the bound, oldest first, expired entries first.
- `src/main.rs`: `parses_add_local_account`.
- `tests/hosts.rs`: `add_local_account_sets_up_hosts_that_store_files` (the
  binary: new and existing host, refusals, then a file stored through
  `BackendSet::open_localdisk` as `serve` does).

Changed tests:
- These used case variants for changes on purpose and now expect the
  refusal or use the stored spelling:
  - `tests/versions.rs`: renamed to
    `commit_through_case_variant_is_refused_and_a_normalization_variant_keeps_the_name`;
  - `tests/namespace.rs`: two move cases and a subtree delete;
  - `tests/pool.rs`: two copy cases.
- `tests/http_tls.rs`: see the Windows fix above.

**Mount gate tests (15, `tests/mount.rs`):** listed in ADR 0011 section 4.
The default setup is the documented one, with write-back and directory
cache shortened to 1 s where a test does not depend on them.

**Mutations (24):**
- Spelling (12): no check, no normalization, and each check site removed
  in turn (commit name and parent, move destination and source, copy
  destination, delete, create-directory parent, the early PUT check and
  its components, `resolve_spelled`).
- Cleanup guard (9): recorded after success, not cleared, version ignored,
  window edge, newest evicted, credential ignored, nothing protected, no
  expiry before eviction, DELETE ignores the record.
- Command (3): no capacity recorded, hint threshold, limits not applied.

All 24 were caught.

**Not run:**
- the Windows client (rclone with WinFsp): WinFsp is not installed on this
  machine's Windows host. rclone v1.76.0 for Windows (SHA-256 checked
  against both sources) is in `%LOCALAPPDATA%\cloude_pool-test\`, and
  Windows `curl.exe` reached a WSL `serve` over loopback TLS (401);
- the Windows server build and tests: the fixes above wait for a CI run;
- other WebDAV clients (Windows' own WebDAV client, davfs2, Finder, Office);
- locks taken by a client through a mount (rclone sends no LOCK);
- PROPPATCH from a client;
- the cleanup guard with clients other than rclone;
- a real browser;
- aarch64.

## M3-3 - the WebDAV handler (2026-12-08)

Change:
- `src/http/dav/` (new): `mod.rs` (dispatch, the twelve methods, `If`
  evaluation, error map), `xml.rs` (bounded request parsing, multistatus
  writing), `href.rs` (paths, hrefs, `Destination`), `ifheader.rs`,
  `body.rs` (upload reader; download stream without a spawned task).
- `src/http/mod.rs`: `router` takes `Option<Dav>`; `/dav` routes go to the
  handler (501 without a data key), without the browser deadline or form
  limit. `guard::challenge` is `pub(crate)`.
- `src/main.rs`: `serve` loads the data key, opens the local accounts and
  the pool (recovery first), and builds the handler; without a key it
  serves without WebDAV.
- `src/storage/pool/read.rs`: the same read, restructured so its future is
  `Send` (per-source futures built by methods before buffering; the
  transaction moved into `read_plan`). No behavior change; the pool tests
  pass unchanged.
- `Cargo.toml`: quick-xml 0.42.0 (new in the lock, 251 entries),
  percent-encoding and httpdate as direct dependencies (already in the
  lock).
- ADR 0011 section 3 with the owner's four M3-3 decisions.

Platform: Linux x86_64 (Arch Linux, rustc 1.100.1). No schema change.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **313 passed, 0 failed**; 4 ignored (unchanged) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok (exit 0); duplicate warnings unchanged (base64, cpufeatures, hashbrown, syn) |
| `cargo audit` | No vulnerabilities in 251 crates (exit 0; 1,629 advisories loaded) |
| `tests/dav.rs` repeated 5 times | 19 passed each time (about 3.2 s per run) |
| Existing tests | All pass unchanged; `tests/http.rs` and `tests/http_tls.rs` only pass `None` for the new router argument |
| Mutation checks (27 deliberate breaks) | 27 caught, 2 of them only after tests were added; 0 equivalent |

**New tests (34):**
- Unit (15):
  - XML: any namespace prefix; `allprop`/`propname`/`prop`; DOCTYPE,
    unbalanced, too deep, too many elements, and wrong roots refused;
    PROPPATCH names; lock owners re-serialized safely; multistatus hrefs
    escaped;
  - paths decoded per segment; encoded `/` and bad UTF-8 refused;
    destinations on other servers or outside `/dav` refused; hrefs encoded;
  - `If` headers: tagged and untagged lists, `Not`, ETags; malformed ones
    refused;
  - ranges per RFC 9110 (suffix, open, clamped, unsatisfiable, ignored
    forms, `If-Range`); PUT preconditions pinned to the observed version;
    declared lengths and lock timeouts; HTTP and ISO dates;
  - the error map: only missing shards and no complete host are 503 with
    `Retry-After`; corruption stays 500; capacity 507; body framing 400;
    missing target 404, missing parent 409.
- `tests/dav.rs` (19), through the router with five local accounts behind
  `FaultyBackend`, a fake wall clock, device credentials, and an owner
  session:
  - every method: OPTIONS, MKCOL (201/405/409/415), PUT create and replace
    with ETags, GET, HEAD, ranges, `If-None-Match` (304), empty files,
    collections (405), DELETE of a subtree, 404 below a missing or file
    parent;
  - PUT: 411 without a length, `X-Expected-Entity-Length`, partial PUT 400,
    `If-Match`/`If-None-Match` including a stale ETag;
  - **PUT preconditions hold at commit:** a PUT conditional on v1 that
    streams while another PUT commits v2 gets 412, and v2 stays;
  - PROPFIND depth 0 and 1 with escaping and encoded hrefs, named and
    unknown properties, `propname`, infinity refused, DOCTYPE refused;
    PROPPATCH refuses each property;
  - a depth-1 PROPFIND of 1,101 entries streamed over three pages as one
    well-formed document;
  - paths and destinations: encoded separators, bad UTF-8, other servers,
    `/admin`, non-http schemes, a missing `Destination`, path-only
    destinations, moves into itself or onto itself, a missing source (404),
    a missing destination parent (409);
  - COPY of a tree, depth 0 COPY, MOVE, a case-only rename, MOVE with
    depth 0 refused;
  - **DAV-1:** a short body, a long body, and a body error each keep the
    old version and ETag and leave nothing staged; a device revoked during
    the upload gets 401 at commit and a lock taken during the upload gets
    423, both with the old version kept and nothing staged;
  - **DAV-2:** one corrupt account is read around; three of five give 503
    before any header, with a plain-text body; when every account fails
    after the headers, the body ends with an error after a verified prefix
    (compared byte for byte), never padded;
  - **DAV-3:** `Overwrite: F` refused with both files intact; `T` replaces
    a file and a directory in one step; a move blocked by a destination
    lock and a COPY whose upload fails both leave the destination as it
    was;
  - **DAV-4:** locks bind their credential (another device with the token
    is refused; the holder needs the token); unknown tokens fail the `If`
    header; an owner browser session honors a device's lock; lock
    discovery (depth infinity on members, depth 0 only on its root);
    shared locks refused; the lock survives a restart, is refreshed, is
    unlocked only by its holder; LOCK on an unmapped URL creates an empty
    file; expiry on the clock; ETag conditions on DELETE and MOVE, tagged
    and untagged `If` ETags, `Not <DAV:no-lock>`;
  - **DAV-5:** all accounts unavailable or rate-limited give 503 with
    `Retry-After` for GET and PUT, while MKCOL and PROPFIND still work;
  - read-only devices read and are refused every write method; revoked
    devices get 401; without a data key `/dav` is 501;
  - **read bound:** with one permit, a second GET waits while a body is
    open, HEAD does not, and the second GET completes once the first body
    is dropped;
  - **on the wire** (the router behind `http::server::serve` on loopback
    TLS, a hyper HTTP/1.1 client): a whole download; a download whose
    accounts fail after the headers reaches the client as a body error
    (rustls: peer closed without `close_notify`) after a verified prefix
    short of `Content-Length`; an upload whose client disconnects mid-body
    leaves the old version, and its staged version was abandoned while the
    server ran (nothing left for recovery after a restart).

**Mutation checks** (throwaway script, one exact replacement per mutant;
focused tests `--lib`, `dav`, `http`; files restored byte-identical). Four
tests were written before the run because the plan named mutants no test
would catch: the PUT race, depth-0 lock discovery, MKCOL with a body, and
`Not` in `If`.
- Caught (25): zero fill or a clean end on a read error; the read bound
  ignored; PUT keeping its staged version after a failed commit; the PUT
  precondition not pinned; PUT accepted without a length; a failed `If`
  ignored; submitted tokens dropped; `If` ETags always matching; the
  destination host unchecked; encoded separators accepted; `Overwrite: F`
  replacing; missing shards or no complete host mapped to 500; depth
  infinity served; PROPFIND stopping after one page; lock discovery
  ignoring depth; `If-Match` ignored on DELETE and on MOVE; MKCOL bodies
  accepted; 201/204 ignoring node identity; a lock refresh using another
  token; `If-None-Match` on GET ignored; a new file answered 204; `Not`
  ignored.
- Caught only after a test was added: a missing MOVE/COPY source answered
  409; a shared LOCK accepted (the first version of that test hit an
  existing lock and was moved to an unlocked file, so the kill is not
  coincidental).
- Two patterns first failed to match after rustfmt and were rebuilt.

**Not run:**
- Any real WebDAV client: rclone (M3-4), the Windows WebDAV client,
  Finder, Office, davfs2. How they treat 403 on depth-infinity PROPFIND,
  403 on PROPPATCH, and 411 on chunked PUTs is unknown.
- Windows, aarch64, and a real network (only loopback).
- Load: concurrent GETs near the bound, read memory at the bound (5.3 MiB
  per read is the ADR 0011 estimate, not a measurement), large PROPFIND
  listings beyond 1,101 entries, long slow uploads.
- Timeouts for slow `/dav` bodies: none exist (ADR 0011 section 3).
- A handler future dropped mid-PUT (rather than a body error): left to
  recovery at the next start by design, not exercised.
- `serve` with WebDAV from the binary: the binary path is covered only by
  the existing tests without a data key; no account can be added from the
  command line yet.

## M3-2 - namespace operations and persistent locks (2026-12-08)

Change:
- `migrations/0007_locks.sql` (`dav_locks`).
- `src/namespace/locks.rs`: `Actor`, `LockToken`, lock, refresh, unlock,
  break, discovery, `check_writable`, and the in-transaction lock check.
- `src/namespace/mod.rs`:
  - the `*_as` variants of mkdir, move, and delete, fenced and
    lock-checked;
  - `MoveMode::Replace`;
  - `ETag` on `Node`;
  - `CommitPrecondition::{MustExist, Matches}`;
  - a wall clock in `Namespace` (`with_clock`);
  - new error variants.
- `src/storage/pool/copy.rs` (`Pool::copy`).
- `Pool::commit_as` and `Pool::open_with_clock`.
- `Grant::actor` and `Grant::lock_holder`.
- ADR 0011 section 2 with the owner's two M3-2 decisions.

Schema version 7. No new dependency; Cargo.lock is unchanged (250 entries).
Platform: Linux x86_64 (Arch Linux, rustc 1.100.1); the earlier slices ran
on WSL2.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **279 passed, 0 failed**; 4 ignored (unchanged) |
| `cargo deny --locked check`, `cargo audit` | **Not run**: neither tool is installed on this machine. No dependency changed since both passed at M3-1. |
| Existing tests | All pass unchanged except the schema version assertions (6 to 7) |
| Mutation checks (38 deliberate breaks) | 36 caught, 3 of them only after tests were added; 2 equivalent |

**New tests (27):**
- Unit (3):
  - generated tokens are version-4 UUIDs and parse;
  - foreign token forms are refused;
  - timeouts are clamped.
- `tests/locks.rs` (20), with a fake wall clock shared by auth and
  namespace, two read-write devices, a read-only device, and an owner
  session:
  - **holder and token:** another device with the token, the holder without
    it, and the system are all refused, for delete, commit, move, and
    replace; reads pass; a moved node leaves its lock behind;
  - **depth infinity:** covers mkdir, delete, and moves into and out of the
    subtree, and the preflight; the holder works inside it; nodes moved in
    fall under it; discovery returns it;
  - **depth 0 on a collection:** protects membership (create, delete,
    rename, move out), not the members' content;
  - a lock inside a subtree blocks deleting, replacing, or moving the
    subtree; the holder's delete removes the lock rows;
  - exclusive conflicts, whoever holds the lock; depth-0 locks on a parent
    and on a member coexist;
  - locking an unmapped path creates an empty file, but not under a missing
    or foreign-locked parent;
  - expiry, refresh, and the 1 h cap; refresh needs the holder and a covered
    path;
  - unlock needs the holder and a path in scope;
  - only an owner session breaks a lock;
  - revoking the device or ending the session releases its locks;
  - read-only devices, the system, and holder-less actors cannot lock; the
    owner text is limited to 4 KiB;
  - locks survive a restart;
  - **live-lock cap:** 1,000 live locks, the next refused, and space
    regained after expiry (1,000 locks plus a full check: about 5 s);
  - **`Replace`:** directory onto directory, file onto directory, directory
    onto file, replaced versions retained; never onto an ancestor of the
    source; onto itself a no-op;
  - **ETags:** format and parsing; `Matches` refuses a stale version and a
    reissued id with another commit time; `MustExist` and `MustNotExist`;
    directories have none;
  - read-only and revoked credentials stop mkdir, move, and delete inside
    the transaction;
  - pool commits and copies honor destination locks; a locked source can
    be copied; a read-only device cannot copy; replacing a destination with
    a lock inside it needs that token;
  - a copy refused at publishing (a fence that passes the preflight only)
    abandons its three staged versions;
  - copying 11,111 nodes is refused before any transfer; 1,111 nodes copy.
- `tests/pool.rs` (4), with local accounts:
  - a copied file is a new version with its own objects on the requested
    hosts, the same bytes, and a new ETag;
  - a directory copy appears complete with empty directories and empty
    files; depth 0 copies the directory only;
  - copies that are refused (exists, `ReplaceFile` onto a directory, onto
    itself, into its own subtree, onto an ancestor, missing paths) stage
    nothing; `Replace` replaces directories and files;
  - a copy whose second file cannot be read (3 of 5 indexes deleted)
    reports `NotEnoughShards`, publishes nothing, abandons and deletes the
    first file's copy, and leaves no reservations.

**Mutation checks** (throwaway script, one exact replacement per mutant;
focused tests `--lib` plus `locks`, `pool`, `namespace`, `auth`; files
restored byte-identical):
- Caught (36), including:
  - lock coverage: depth ignored, the node's own lock ignored, subtree
    locks ignored;
  - the token or the holder not required;
  - expiry, device revocation, and session revocation ignored;
  - the lock cap off by one;
  - a new depth-infinity lock checking only its node;
  - refresh or unlock ignoring the holder or the path;
  - a device allowed to break locks;
  - move or delete keeping lock rows;
  - each lock scope of move, delete, commit, mkdir, and copy removed;
  - `Replace` onto an ancestor;
  - `ReplaceFile` onto directories;
  - copy into its own subtree;
  - the commit time ignored in `Matches`;
  - `MustExist` creating;
  - each fence removed (mkdir, pool commit, copy preflight, copy publish);
  - copy keeping staged versions after a failure;
  - copy reporting the write error instead of the read error;
  - copy depth ignored.
- Caught only after a test was added:
  - the source parent dropped from the move check (moving a member out of
    a depth-0-locked collection);
  - copy keeping staged versions when publishing fails;
  - the copy preflight fence (new with that test).
- Equivalent (2):
  - The live-lock clause requiring a live root. Every path that tombstones
    nodes (delete, `Replace`, copy with replace) removes the lock rows
    first. The clause stays as defense in depth.
  - The `missing == path` guard when locking an unmapped path. The commit
    that creates the empty file resolves the parent and reports the same
    `NotFound` (or `NotADirectory`).

**Not run:**
- `cargo deny` and `cargo audit` on this machine (see the table).
- Any WebDAV request: the handler is M3-3; these are library calls.
- Lock-check cost under load beyond the 1,000-lock test; copy throughput.
- Concurrency races between a copy's transfer and changes to its source
  (the design copies the snapshot; no test interleaves them).
- Windows and aarch64.

## M3-1 - row-granular streaming reads (2026-12-08)

Change: `src/storage/pool/read.rs` rewritten (ranged header and row gets,
windows, bounded read-ahead, mid-stripe replacement), `PoolOptions`
`read_window_frames` (default 16) and `read_ahead` (default 2) with bounds,
`VersionIdentity::rows_for_range` and `StripeGeometry::rows_object_range`,
a get log in the fault wrapper (`Faults::record_gets`), ADR 0011 with the
owner's M3 decisions, ADR 0007 updated. `READ_CHUNK` is gone. No new
dependency; Cargo.lock unchanged (250 entries). Platform: Linux x86_64
(WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **252 passed, 0 failed**; 4 ignored (unchanged) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok |
| `cargo audit` | No vulnerabilities in 250 crates (exit 0) |
| Every M1b-4 read test | Passes on the new path: round trips of every size, ranges across frames and stripes, all k-of-n subsets, mixed hosts, corrupt/swapped/damaged shards, crash recovery, backups |
| Mutation checks (9 deliberate breaks) | 8 caught, two of them only after a test was added or the mutant rebuilt; 1 equivalent under the backend contract |

**New tests (6):**
- `rows_for_a_range_cover_its_frames_only` (unit): rows of frames inside
  rows, straddling rows, and across stripes; object offsets of rows.
- `small_ranges_fetch_only_their_rows_whatever_the_stripe_size`: 1-byte and
  4 KiB reads in 4-frame and 48-frame stripes, and the last byte, touch
  exactly 3 objects, all data shards, and fetch at most 3 × (header + 2
  rows). Measured 196,944 or 393,552 bytes.
- `bytes_before_the_first_one_sent_do_not_grow_with_the_stripe`: equal bytes
  (590,160) fetched before the first byte for 16-frame and 48-frame stripes.
- `read_ahead_stays_bounded_and_overlaps_downloads_with_sending`: with the
  client not reading, fetching continues past the first window (overlap) and
  stops within read-ahead + 2 windows (measured 1,179,984 of about 4.2 MB).
- `a_copy_failing_partway_through_a_stripe_is_replaced_there`: a data shard
  truncated after two rows serves the first windows, then parity replaces it
  mid-stripe; exact bytes.
- `a_damaged_header_costs_only_its_own_get`: a copy whose header does not
  parse is dropped on arrival; no whole-object downloads.
- The options test also refuses window and read-ahead values out of range.

The three streaming tests passed 10 of 10 repeated runs (they depend on
scheduling only through bounds and the deterministic poll order of
`try_join`).

**Mutation checks:**
- Caught:
  - rows never kept across windows;
  - every window refetching from its first row;
  - read-ahead unbounded;
  - the window option ignored (whole stripes);
  - a failed fetch fatal instead of replaced;
  - held rows treated as enough;
  - the early header check removed (caught after
    `a_damaged_header_costs_only_its_own_get` was added);
  - parity preferred over data (the first version of this mutant reversed
    the input order, which the index-ordered map undoes; rebuilt to reverse
    the map iteration, then caught).
- Equivalent: the fetched-length check removed. The backend contract
  guarantees exact lengths; with a violating backend the decoder would fail
  reading outside its rows (an internal error), never produce wrong bytes.
  The check stays as defense in depth.

**Not run:**
- Throughput or latency measurements; localdisk has no network latency.
- Windows and aarch64.
- Concurrent reads: their number is not bounded here; the WebDAV handler
  (M3-3) must bound it.

## M2-3 - login rate limits, log check, and the M2 gate (2026-12-08)

Change: `src/http/limit.rs` (`LoginLimiter`, `LoginLimits`, `ClientAddr`),
the login handler charging attempts, the accept loop inserting each
connection's peer address, `router` taking the limiter, `serve` building it
on the monotonic clock, `tests/log_sites.rs`, new tests in `tests/http.rs`
and `tests/http_tls.rs`, ADR 0010 sections 8-9. tower 0.5.3 moved from
dev-dependencies to dependencies; it was already built for axum, and
Cargo.lock is unchanged (250 entries). Platform: Linux x86_64 (WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **246 passed, 0 failed**; 4 ignored (unchanged) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok; duplicate warnings unchanged (base64, cpufeatures, hashbrown, syn) |
| `cargo audit` | No vulnerabilities in 250 crates (exit 0) |
| Mutation checks (14 deliberate breaks) | 13 caught; 1 survived and a test was added that catches it; details below |

**New tests (12):**
- Six limiter unit tests (fake clock):
  - burst then one per interval, never more than a burst after quiet;
  - successes and unchecked attempts cost nothing;
  - the global bucket holds every source but loopback, and a refusal charges
    nothing;
  - IPv6 per /64, IPv4-mapped as IPv4;
  - the table stays at its bound and drops refilled buckets first;
  - zero limits still allow one attempt.
- Three router tests:
  - per-source and global limits, alike for wrong usernames and the right
    password;
  - fresh sources and loopback (`127.0.0.1`, `::1`, mapped) unaffected;
  - refill after the interval, with no permanent lockout;
  - cross-origin posts refused first and uncharged;
  - a refused login leaves the presented session alone;
  - `Retry-After` rounded up to whole seconds.
- Two over loopback TLS:
  - the real peer address reaches the limiter;
  - `the_server_log_contains_no_secrets`: the binary through logins,
    device creation, DAV with good, forged, malformed, and owner-password
    Basic credentials, ambiguous credentials, a stale cookie, the rate limit,
    logout, SIGTERM, and `reset-password`. Stderr stays empty and none of
    eleven secrets appears in any output.
- `tests/log_sites.rs`: library code writes output only at the two reviewed
  sites.

**Mutation checks:**
- Caught:
  - loopback not exempt;
  - refunds as no-ops;
  - a one-token-larger burst;
  - IPv6 keyed by the full address;
  - no IPv4-mapped canonicalization;
  - the global bucket ignored;
  - no pruning, and an unbounded table;
  - successes charged;
  - the client address ignored by the handler, and not inserted by the
    server;
  - an `eprintln!` of the Authorization header in the DAV guard, caught by the
    binary log test and by the site list independently.
- Survived, then covered: `Retry-After` not rounded up. A test with a 1.5 s
  interval now catches it.

**M2 gate** (roadmap M2 and the M2 rows of the acceptance matrix in
`docs/access-and-mounting.md`):

| Gate item | Evidence |
|---|---|
| Unauthenticated callers cannot list or read data or placements | `every_dav_method_requires_valid_credentials` (13 methods, three paths, each credential fault listed under M2-2: 401 with a challenge, no redirect); `owner_routes_require_a_session_before_anything_else`; `public_routes_reveal_nothing_and_everything_else_is_denied`. No data or placement route exists yet, so this tests the boundary; M3/M4 handlers must be retested behind it. |
| Invalid, expired, revoked, read-only devices | `dav_capabilities_expiry_and_revocation_are_enforced`; `device_credentials_authenticate_mounts_only` and `device_credentials_expire_and_are_bounded` (`tests/auth.rs`) |
| Devices never administer | `device_credentials_never_administer` (403 on `/admin` and `/api`, also with a valid cookie); no host or account route exists yet |
| Cookie mutations need CSRF and our Origin | `cookie_mutations_need_the_csrf_token_and_our_origin`, `browser_dav_requests_need_csrf_for_mutations` |
| Login, logout, expiry, rotation | `login_sets_a_strict_cookie_rotates_sessions_and_fails_alike`, `sessions_end_by_logout_idle_time_and_password_reset` |
| Login rate limits without permanent lockout | the three router tests and six unit tests above, `login_limits_see_the_connections_peer_address` |
| Revocation fences a commit | `commits_are_fenced_by_the_credential_inside_the_transaction` (library level; DAV wiring is M3) |
| HTTPS only, no insecure fallback | `serves_https_only_with_the_trusted_certificate` (cleartext gets no HTTP response, an untrusting client fails); there is no cleartext mode |
| Restore does not revive credentials | `a_restored_database_revokes_every_session_and_device` |
| No secret-bearing logs | `the_server_log_contains_no_secrets`, `library_code_writes_output_only_at_reviewed_sites`, `debug_output_never_contains_secrets`, and the binary `init-owner`/`reset-password` checks |

**Not run:**
- Windows (aws-lc-sys build, SIGTERM, which the log test sends only on
  Unix, key permissions) and aarch64.
- Real browsers and rclone.
- Load or timing measurements: the limit values are judgement.
- A reverse proxy (not supported; every client would share the loopback
  bucket).
- WebDAV (M3).

## M2-2 - HTTPS service and authentication boundaries (2026-12-08)

Change: `src/http/` (`mod.rs` routing and security headers, `guard.rs`
owner/DAV guards, `admin.rs` login and device/session page, `html.rs`,
`server.rs` bounded TLS accept loop, `tls.rs` owner PEM or generated
self-signed certificate), the `serve` command, `Auth::policy`,
`clock::utc_date`/`utc_text`, ADR 0010, `tests/http.rs`, `tests/http_tls.rs`.

**Dependencies:**
- Direct: axum 0.8.9, hyper 1.13.1, hyper-util 0.1.21, rustls 0.23.48
  (aws-lc-rs provider, post-quantum preferred), tokio-rustls 0.26.6, rcgen
  0.14.12, base64 0.23.1, serde 1.0.229, serde_urlencoded 0.7.1.
- Tokio gains `net` and `signal`.
- Dev-only: tower 0.5.3, hyper `client`, http-body-util 0.1.5.
- Cargo.lock grew from 178 to 250 entries. It also lists optional crates
  (ring, x509-parser) that nothing builds; `cargo tree --target all -e all`
  finds no dependents.
- **Licenses:** ISC and BSD-3-Clause are now allowed globally (owner
  decision). The reed-solomon-simd exception is folded into that.
- **Provider:** aws-lc-rs was chosen over ring because rustls 0.23.48
  deprecates ring for lacking post-quantum key exchange.
- **aws-lc-sys** (native C/asm) built with the C compiler; CMake was not
  used.

Platform: Linux x86_64 (WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **234 passed, 0 failed**; 4 ignored (unchanged) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok; duplicate warnings: base64 (0.22 for sqlx, 0.23 for pem and us), cpufeatures, hashbrown, syn |
| `cargo audit` | No vulnerabilities in 250 crates (exit 0) |
| Router matrix (`tests/http.rs`, 10 tests, no network) | See below |
| Loopback TLS (`tests/http_tls.rs`, 6 tests) | See below |
| Mutation checks (47 deliberate breaks) | 45 caught, 2 equivalent; details below |

**Router matrix:**
- Every DAV method (13, unknown ones included) on `/dav`, `/dav/`, and a
  nested path answers 401 with a Basic challenge and no redirect. This holds
  without credentials, with an empty or tampered app password, with the
  owner password, with the wrong username, with an unknown id, with Bearer,
  and with malformed Basic.
- Read-only devices: 403 on every mutating and unknown method; reads reach
  the (501) handler.
- Expiry and revocation take effect on the next request.
- Device credentials get 403 on `/admin` and `/api`, also together with a
  valid cookie.
- Basic together with a cookie is 400.
- Cookie mutations are refused without a token, with a wrong one, with
  another session's token, with a wrong header token, with a duplicated
  field, with a JSON or `text/plain` body, with a foreign, `http:`, or
  `null` Origin, and with `Sec-Fetch-Site: cross-site`.
- Login gives identical failures, a `__Host-` cookie with Secure, HttpOnly,
  SameSite=Lax, and a 30-day Max-Age, rotation, a cross-origin refusal, and
  413 for large bodies.
- Logout, the 7-day idle limit, and password reset end access.
- Labels are escaped, the app password is shown once, and GET changes
  nothing.
- Security headers are present on every response, 404s included.

**Loopback TLS:**
- Generated certificate: reuse, renewal on names or expiry, repair of a
  damaged pair, refusal of a 0644 key, permissions 0700/0600.
- Owner PEM files: a mismatched key, an empty file, an oversized file, and
  a missing file are each refused; errors carry no key material.
- Over TLS:
  - ALPN `http/1.1` and X25519MLKEM768 negotiated;
  - the login flow and the admin page work;
  - an untrusting client fails;
  - cleartext HTTP gets no HTTP response.
- Limits:
  - the connection bound makes a second client wait;
  - handshake, header, and idle keep-alive deadlines close connections;
  - shutdown finishes within 5 s with a handshaking connection and a
    kept-alive connection open.
- Binary: `serve` refuses before `init-owner`, then prints the certificate
  source, the fingerprint (it matches the file), and the address, and serves
  `/login` (200) and `/dav/` (401) over TLS.

**Mutation checks:**
- First run: 38 caught.
- Two mutations needed rewording after formatting and one did not compile;
  all three were caught when rerun.
- Four first survived and tests were added:
  - a wrong CSRF token in the header on owner routes;
  - the same on browser DAV;
  - a form body sent as `text/plain`;
  - a kept-alive connection not closed at shutdown.
- **Equivalent mutants:**
  - The owner guard as `route_layer`: axum 0.8.9 guards 405 answers either
    way. `layer` is kept.
  - A device expiry of 0 days: `Auth::create_device` rejects an expiry at or
    before now.

**Not run:**
- Windows (aws-lc-sys build, signals, key permissions) and aarch64.
- Real browsers and rclone; the clients were rustls and hyper.
- Login rate limits and a check that logs are free of secrets (M2-3).
- WebDAV (M3).
- Timing measurements.
- A reverse proxy (not supported).

## M2-1 - owner login, sessions, device credentials, commit fence (2026-12-08)

Change: migration `0006_auth.sql` (owner, sessions, devices, invariant
triggers, restore revocation trigger), `src/auth/` (Argon2id hashing,
secrets, `Auth`, `Grant`), `WriteFence` in `metadata`, `WallClock` in
`clock`, `Pool::commit_fenced`, `init-owner` and `reset-password` commands,
ADR 0009, `tests/auth.rs`, and schema-version expectations raised to 6. New
direct dependencies: argon2 0.6.0 (with blake2 0.11.0, password-hash 0.6.1,
phc 0.6.1, base64ct 1.8.3) and rpassword 7.5.5 (with rtoolbox 0.0.6); all
MIT and/or Apache-2.0. `subtle` was tried and removed (BSD-3-Clause; HMAC
`verify_slice` gives the constant-time comparison). rpassword's unsafe
termios/console FFI was read. Platform: Linux x86_64 (WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **208 passed, 0 failed**; 4 ignored (three helper processes, one fixture writer) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok; duplicate warnings unchanged (cpufeatures, hashbrown, syn) |
| `cargo audit` | No vulnerabilities in 178 crates |
| Binary end to end | `init-owner` reads the password twice from stdin, refuses a mismatch, a short password, and a second owner, and never prints the password; `reset-password` refuses without an owner and ends the existing session |
| Mutation checks (31 deliberate breaks) | All caught: session idle, absolute expiry, and revocation each ignored; last use touched always or never; session limit off by one or not least-recently-used; pruning disabled; logout a no-op; revoke-others ignoring the kept session; device secret, username, expiry, or revocation unchecked; device administering; fence ignoring read-only, invalid credentials, session revocation, or device revocation; reset or restore keeping sessions or devices; password minimum, hash-parameter bound, CSRF check, or id binding of device verifiers removed; device last use never updated; username not normalized; device limit counting expired credentials; password check skipped |

Two mutations first survived and tests were added: a session logged out
between upload and commit, and a device's last use after the interval.

Not run or not implemented: Windows (no-echo prompt, permissions), aarch64,
timing measurements of login failures, rate limits (M2-3), and any network
service: HTTP/TLS, cookies, Basic auth, CSRF/Origin enforcement, and DAV
are M2-2/M3. Namespace mutations are not fenced yet (M3/M4).

## M1b-5 - data-key storage, metadata backup and restore (2026-12-08)

Change: migration `0005_keys_backups.sql` (keyring, backup settings and
accounts, checkpoints and copies, restores), `src/keys.rs` (key file,
recovery key, envelope, `Keyring`), `src/backup/` (settings, checkpoints,
retention, cleanup, restore), `init-keys` and `restore` commands in the
binary, ADR 0008, `tests/backup.rs`, and schema-version expectations raised
to 5. No new crates or features. Platform: Linux x86_64 (WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **184 passed, 0 failed**; 4 ignored (three helper processes, one fixture writer) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok; duplicate warnings unchanged (cpufeatures, hashbrown, syn) |
| `cargo audit` | No vulnerabilities in 171 crates |
| Interrupted backup (future dropped while one account stalls) | Checkpoint `failed` at reopen, every part at both destinations deleted, staging empty, next backup works; 15 of 15 repeated runs passed |
| Binary end to end | `init-keys` prints a parseable recovery key once and refuses a second run; `restore` with the key on stdin rebuilds the tree and key file; a wrong key, a malformed key, and a missing source fail without creating anything |
| Mutation checks (20 deliberate breaks) | 19 caught, 1 equivalent: interrupted checkpoints not failed, retention off by one, seq ignoring restores, overlap checked one way, failed checkpoints not cleaned, failed destination kept live, checkpoint complete with no copy, key-file permissions unchecked, key file matched without `key_check`, restore oldest first, one copy per part only, existing state overwritten, `highest_seen` lost, wrong key reported as no backup, key file not written, part verification skipped, restored checkpoint left `writing`, wrong data key accepted, unknown backup account accepted |

One survivor is equivalent: dropping the pool comparison in `Keyring::load`
changes nothing, because `key_check` is derived with the pool id and already
rejects another pool's key file. Two mutations first survived and tests were
added: a backup directory that is a parent of the state directory or of an
account root, and a part whose frames authenticate but whose trailer MAC is
wrong.

Gate item covered: restore without the working database or key file, using
only the recovery key and backup sources: tree with empty directories, files
readable through the restored key, local directory, accounts, or both;
parts combined across sources; fallback past a damaged newest checkpoint;
wrong recovery key, no backups, and a non-empty state directory refused.

Not run or not implemented: Windows (key-file ACLs not checked), aarch64,
power-loss testing, any provider (M8). Not implemented: scheduled backups
and the settings page (M4), key rotation, reconciliation of entries restored
from an old checkpoint (M5/M6), and sweeping orphaned objects (ADR 0008
section 4). `AccountRemoved` is untested because no account removal exists.

## M1b-4 - content write/read path (2026-12-08)

Change: migration `0004_content.sql` (pool identity, version content, shard
rows, acknowledgement trigger), `src/storage/pool/` (write, commit, read,
abandon, recovery), transaction-level namespace version functions,
`MetadataStore` one-pool claim, ADR 0007, `tests/pool.rs`,
`tests/pool_crash.rs`, and schema-version expectations raised to 4. New
direct dependencies: getrandom 0.4.4 and futures-util 0.3.34 (both already
in the lock; crate count unchanged). Platform: Linux x86_64 (WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **165 passed, 0 failed**; 4 ignored (three helper processes, one fixture writer) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok; duplicate warnings unchanged (cpufeatures, hashbrown, syn) |
| `cargo audit` | No vulnerabilities in 171 crates |
| Process-kill tests (SIGKILL) | Mid-upload and after upload: old version current and readable, every new object deleted, staging empty, no reservations. After commit: new version current, both versions' objects retained |
| Mutation checks (26 deliberate breaks) | All caught: commit check and acknowledgement trigger each disabled alone, write acknowledged without a complete host, reconciled object counted unverified, MAC check skipped, no retry after a provably absent put, definite failure recorded as unknown, unattempted rows left planned, long body accepted, uncommitted/out-of-range/wrong-key reads, bad shard not bypassed, named shard not blamed, indexes not kept distinct, copies of only one host used, cleanup mishandling not-found, cleanup without delete, recovery not abandoning, staging not cleared, two pools per store, usage not settled, abandoned reservations dropping stored shards, salt missing from object names, cross-host shard account, backward shard state |

Gate items covered: exact round trips for 0 bytes to 3 MiB across frame,
stripe, and profile boundaries on two hosts; ranges across frames and
stripes; all ten 3-of-5 and all three 1-of-3 subsets, and one index too few
failing with nothing written; indexes combined across hosts; corrupted
reads, a swapped object of another stripe, and a bit flip bypassed, with
only a verified prefix written when too few good indexes remain; a failed
overwrite keeping the previous version; ambiguous puts reconciled. One
mutation (indexes not kept distinct) first survived; a test where one index
has copies on two hosts was added.

Not run: Windows (kill test written for TerminateProcess but not
executed), aarch64, power-loss testing, any provider (M8). Not implemented:
deadlines, backoff, and health state (M6); reconciliation of unknown rows on
committed versions (M6); persisted keys and restore (M1b-5, since done).

## M1b-3 - per-host placement and capacity reservations (2026-12-08)

Change: migration `0003_capacity.sql` (account capacity observations,
reservations, staged-only trigger), `src/storage/placement/` (pure planner
and `CapacityLedger`), ADR 0006, `tests/placement.rs`, and schema-version
expectations raised to 3. No new crates or features. Platform: Linux x86_64
(WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **143 passed, 0 failed**; 3 ignored (two helper processes, one fixture writer) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok; duplicate warnings unchanged (cpufeatures, hashbrown, syn) |
| `cargo audit` | No vulnerabilities in 171 crates |
| Mutation checks (21 deliberate breaks) | All caught: unknown limit read as unlimited (planner and ledger), headroom ignored, Repair keeping headroom, reservations ignored (planner, ledger bytes, ledger objects), slot limit ignored, least room first, bytes-only order, undersized host narrowed, two indexes on one account, lifecycle/availability/max-object-size unchecked, last stripe oversized, staged and size checks skipped, settle not counting usage, partial commit after a later host error, staged trigger disabled |

Two mutations first survived and the tests were tightened: an evenly divisible
test size hid an oversized last stripe, and the trigger test was refused by
the primary key, not the trigger. A randomized search showed that ordering by
bytes alone places fewer stripes than fit when object slots bind; selection
now orders by objects an account can still take (ADR 0006), which matched the
exact bound in 200,000 random cases (evidence, not a proof). Not run:
Windows, aarch64, and any provider (M8). The concurrency test serializes
through the single writer connection; multi-process access is excluded by the
state lock (M1a), not by this test.

## M1b-2 - host/account registry and backends (2026-12-08)

Change: migration `0002_hosts_accounts.sql`, `src/hosts/` (registry,
backend contract, localdisk, fault wrapper), `src/clock.rs` (system and fake
clocks), the transaction helper moved from `namespace` to `metadata` (shared,
unchanged behavior), ADR 0005, `tests/hosts.rs`, `tests/backend.rs`, and an
M1a-to-M1b schema upgrade test. Tokio features added: fs, io-util, sync,
time. No new crates. Platform: Linux x86_64 (WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **127 passed, 0 failed**; 3 ignored (two helper processes, one fixture writer) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok; duplicate warnings unchanged (cpufeatures, hashbrown, syn) |
| `cargo audit` | No vulnerabilities in 171 crates |
| Mutation checks (13 deliberate breaks) | All caught: overwrite allowed, long body accepted, quota ignored, range unchecked, no staging cleanup, reservation never released, missing account directory reported as a missing object, wrong condition precedence, full quota blocking reads, hidden objects listed, nested roots allowed, state-directory overlap allowed, unknown limit admitting |

The contract suite runs against localdisk and against the fault wrapper with
no faults. Not run: Windows (directory fsync is skipped there by design; hard
links and locking untested), non-ext4 filesystems, power-loss testing of the
put publication sequence, and any provider (M8). A first version of the
latency test hung because of a race in the test itself (two chained fake-clock
waits); it was rewritten to one delayed operation per task.

## M1b-1 - storage format v1 (2026-12-07)

Change: `src/storage/format/` (keys, layout, header, stripe), ADR 0004,
`tests/format.rs`, `tests/format_fixtures.rs`, 13 fixture objects in
`tests/fixtures/format-v1/`, `.gitattributes` (fixtures binary), new
dependencies (aes-gcm 0.11.1, hkdf 0.13.0, hmac 0.13.0, sha2 0.11.3,
zeroize 1.9.2, reed-solomon-simd 3.1.0), a crate-scoped BSD-3-Clause
exception in `deny.toml` (approved by the owner 2026-12-08), and dependencies built
at opt-level 2 in dev/test profiles. Platform: Linux x86_64 (WSL2) only.

| Check | Result |
|---|---|
| `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings` | Passed |
| `cargo test --locked --all-targets` | **98 passed, 0 failed**; 3 ignored (two helper processes, one fixture writer) |
| `cargo deny --locked check` | advisories, bans, licenses, sources ok; duplicate warnings for cpufeatures (new: 0.2 via the codec, 0.3 via RustCrypto), hashbrown, syn |
| `cargo audit` | No vulnerabilities in 171 crates |
| Mutation checks (9 deliberate breaks) | All caught; the first run missed a constant nonce and data-first ordering, and tests were added for both |
| Independent layout rebuild | The 13 stored objects equal a rebuild from ADR 0004 using the primitives directly |
| Codec engines (scratch, release) | Naive, NoSimd, SSSE3, AVX2, and default produce identical parity in 56 cases |

Not run: Windows, aarch64 (the NEON codec engine), big-endian targets,
fuzzing, and memory measurement (memory is bounded by construction, not
measured). Nothing writes shards to disk or a backend yet.

## M1a status - Windows verification deferred (2026-12-07)

Owner decision: M1a is recorded as **verified on Linux only**. Windows is an
open gate item, not a pass. Not run: the CI workflow (the local git
repository has no remote), any Windows or MSVC build, Windows file locking
(`LockFileEx`), Windows path handling, and the process-kill tests on Windows.
Ways to close it later: native Rust plus MSVC Build Tools on Windows, a
GitHub (or other) CI run, or a partial cross-compiled run from WSL.

## M1a follow-up - single writer (2026-12-07)

Owner decision: always exactly one writer connection. Removed the writer
setting (`ConnectionLimits` became `ReadConnections`; the
`--write-connections` flag is gone and is now rejected as a usage error). The
daemon reports "connections: N read, 1 write". `BEGIN IMMEDIATE` is kept for
writes.

| Check | Result |
|---|---|
| `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo deny --locked check` | Passed |
| `cargo test --locked --all-targets` | **67 passed, 0 failed**; 2 ignored helper processes. Concurrency tests run with 1 and 4 readers; the mixed test uses 8 readers |

The "multiple writers" results in the next entry describe the removed setting.

## M1a follow-up - state lock and configurable connections (2026-12-07)

Change: `src/state.rs` (exclusive state-directory lock), `ConnectionLimits`
(read and write connection counts, 1-64), daemon flags `--read-connections`
and `--write-connections`, and `BEGIN IMMEDIATE` for every write transaction.
See ADR 0003 section 5.

| Check | Result |
|---|---|
| `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo deny --locked check` | Passed |
| `cargo test --locked --all-targets` | **67 passed, 0 failed** (15 lib unit, 2 binary unit, 2 delete-failure, 28 namespace, 9 persistence, 2 state-lock, 9 versions); 2 ignored helper processes |
| Lock across processes (`tests/state_lock.rs`) | While a child process holds the store, the library gets `AlreadyLocked` and the daemon binary exits 1 with "in use by another cloude_pool process". After the child is killed, the lock is free again and the child's committed write is present |
| Multiple writers | Concurrent same-name creates, cross-moves, and delete-versus-create races pass with 1 and 4 writers. A mixed test with 8 writers and 8 readers leaves no orphans, an ok integrity check, and every live node reachable from the root |
| Mutation: plain `BEGIN` for writes | 4 concurrency tests fail; code restored |
| Mutation: lock never taken | 2 lock tests fail; code restored |
| `cargo run -- --state-dir <tmp> --read-connections 2 --write-connections 2` | Exit 0; reports "connections: 2 read, 2 write" |

Not established: Windows `LockFileEx` behavior (code path compiled only on
Linux here), state directories on network filesystems (advisory locks may not
work there), and write throughput with more than one writer (no gain is
expected; it was not measured).

## M1a follow-up - delete failure tests and timing (2026-12-07)

| Check | Result |
|---|---|
| `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo deny --locked check` | Passed |
| `cargo test --locked --all-targets` | **59 passed, 0 failed** (12 unit, 2 delete-failure, 28 namespace, 8 persistence, 9 versions); 1 ignored helper process |
| Injected failure (`tests/delete_failures.rs`) | A trigger aborts the delete partway, after deeper levels were already tombstoned inside the transaction. Afterwards every node, ID, version pointer, and timestamp is unchanged; no orphans; integrity check ok. Without the fault, the same delete succeeds with complete counts |
| Process kill during delete | A child process deletes a 5.6k-node tree and is killed (`Child::kill`) at 0-150% of the measured delete time. Ran 4 times: kills up to 70-100% of the window left the tree fully intact; later kills left it fully deleted. Never a partial tree or an orphan; `PRAGMA integrity_check` ok; a reported commit was always durable |
| Release timing (temporary test, since removed) | 11k nodes 21 ms; 111k nodes 0.25 s; 1.1M nodes 2.3 s. The next write after each delete took 2-3 ms |

Limits: killing the process is not power loss, because the OS still writes
cached pages to disk. Real power loss or storage failure was not tested. The
kill test was run on Linux only.

## M1a follow-up - recursive delete and dependency audit (2026-12-07)

Change: `Namespace::delete` now deletes a non-empty directory together with
its entire subtree in one transaction, and returns a `DeleteSummary` (see ADR
0003 section 4). `NamespaceError::DirectoryNotEmpty` was removed. Added
`deny.toml` and a CI `dependencies` job.

| Command | Result |
|---|---|
| `cargo fmt --check` | Passed |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed, no warnings |
| `cargo test --locked --all-targets` | **57 passed, 0 failed**: 12 unit, 28 namespace, 9 versions, 8 persistence |
| `cargo deny --locked check` (cargo-deny 0.22.3) | advisories ok, bans ok, licenses ok, sources ok; 2 duplicate-version warnings (`hashbrown`, `syn`, both via sqlx) |
| `cargo audit` (cargo-audit 0.23.0, 1626 RustSec advisories, 156 crates) | No vulnerabilities reported |
| Mutation: tombstone parents first / only the target | Each made 5 tests fail (unit race test, 3 namespace, 1 persistence); code restored |

New delete coverage: a nested subtree with files and empty directories,
summary counts, siblings untouched, retained versions, reuse of names without
resurrecting children, a 64-level chain, a 300-entry directory, descendants
deleted earlier or moved in/out, root and missing paths, persistence across
restart, and creates racing with a delete (raw SQL confirms no live node under
a tombstoned parent). Not established: delete timing on very large trees,
behavior under injected failure partway through a delete (atomicity rests on
the single transaction), Windows, and the CI workflow itself.

## M1a - Rust foundation and persistent namespace (2026-12-07)

Environment: Linux x86_64 (WSL2), rustc/cargo 1.100.1 from `rust-toolchain.toml`.
Dependencies were downloaded from crates.io. Tests use temporary local
directories only: no network access at runtime, no credentials, no providers.

| Command | Result |
|---|---|
| `cargo fmt --check` | Passed (exit 0) |
| `cargo clippy --all-targets -- -D warnings` (also with `--locked`) | Passed, no warnings |
| `cargo test` / `cargo test --locked --all-targets` | **52 passed, 0 failed, 0 ignored**: 11 unit, 25 namespace, 9 versions, 7 persistence |
| `cargo build --locked --release` | Passed |
| `cargo run -- --state-dir <tmp>` | Opened and migrated the database; reported SQLite 3.54.1, schema version 1. Relative or missing directories exit 1; bad arguments exit 2 |
| Mutation check: cycle guard disabled | Two tests failed as expected; guard restored |

Covered: path and name validation, every namespace operation (stat, list with
pagination, create_dir, move/rename, delete, and stage/commit/abandon/inspect
versions), duplicates (including case and NFC variants), invalid paths, empty
and nested-empty directories, moving into self or a descendant, conflicting
destinations, atomic file replacement, preconditions, rollback with no partial
changes, restart persistence, no ID reuse, migrations applied once, snapshot
and restore into a fresh state directory, concurrent same-name creation, and
concurrent cross-moves. SQLite triggers were checked against direct invalid SQL.

**Not run or not established:** Windows build and tests (CI workflow written
but never executed), macOS, GitHub Actions, advisory and license tooling
(at this point; since run, see the follow-up above; licenses inspected through
`cargo metadata`, all permissive), crash or power-loss tests beyond dropping
the store without `close()`, fuzz/property tests, and large-tree performance.
The `cargo test` result does not cover content storage, auth, mounts, or any
other planned feature.

---

# Earlier record - Rust documentation revision

Date: 2026-12-07. Environment: Linux, Python 3.13.5. Inputs were reopened from the
exact supplied v2 ZIP and Rust assessment. This revision changes documentation,
Claude configuration/skill content, and ignore patterns, not production code.
No live account, cloud credentials, or provider traffic was used.

## Checks actually executed

| Check | Result | Scope |
|---|---|---|
| Reference adapter tests | **44 passed in 0.14s**, no skips | Unchanged Python behavior; temporary local data only |
| Reference bytecode compilation | Passed | Source/tests compiled with cache outside the deliverable |
| Byte-for-byte preservation | Passed, 6 code/test/metadata files | Four Python source files, test file, and pyproject.toml versus v2 |
| Reference CI preservation | Passed | Workflow unchanged; no GitHub Actions run claimed |
| Namespace/failure specification preservation | Passed, 2 documents | Existing language-neutral behavior kept byte-for-byte |
| Skill structural validation and packaging | Passed | Complete updated skill, eight files; not behavioral Claude testing |
| Configuration parsing | Passed | TOML, YAML, JSON, rule/skill frontmatter |
| Local Markdown target audit | Passed | Referenced files exist; not remote URLs or full rendering |
| Language/path consistency audit | Passed | No active Go commands, package paths, or production-language instruction |
| Retired instruction-file audit | Passed | No retired root file, imports, or textual references restored |
| Implementation-status audit | Passed | No Cargo package, lockfile, toolchain file, Rust source, or empty production tree |
| Archive integrity and skill identity | Passed | ZIP CRC/path checks; embedded skill matches standalone skill byte-for-byte |

## Commands run

From `prototypes/python-adapter/`, with dependencies already present:

```bash
PYTHONPATH=src PYTHONDONTWRITEBYTECODE=1 python -m pytest -q -p no:cacheprovider
PYTHONPYCACHEPREFIX=/mnt/data/rust_revision/checks/pycache python -m compileall -q src tests
```

The second command's path is the review environment's external cache location,
not a required project path. Source-path testing avoids an unnecessary install
for this unchanged prototype. No new editable installation, wheel build, clean
dependency resolution, or package compatibility result is claimed this time.

The available skill validator and packager were run against the full updated
pool-change directory. A separate static audit parsed configuration, checked
local links, compared preserved files against v2, inspected language/instruction
status, and compared the two archives. Those authoring/validation tools are not
production dependencies. Generated caches and review scripts are not included.

The main archive and separate skill archive contain exactly the same complete
updated skill. Earlier uploaded archives and their standalone skills are unchanged.

## Not executed and not established

No Rust compiler or Cargo executable is available in this environment, and no
Rust application exists in the project. No Rust build, test, resolved dependency
set, advisory/license audit, benchmark, fuzz run, or native-target build was run.
No auth, database namespace, codec, mirror engine, WebDAV, admin UI, provider
probe, or recovery mechanism was implemented. The acceptance tables are plans.

Windows, Linux/Windows mounts, GitHub Actions, Claude Code, the twelve skill
behavioral examples, adversarial security, crash/power-loss tests, and disaster
recovery were not executed. The 44 reference adapter tests prove none of those
future features. Future Cargo commands are clearly conditional on M1a code.

Sources in docs/sources.md retain the supplied assessment's provenance; external
sources were not freshly researched in this editing task. Recheck exact releases,
APIs, advisories, native requirements, and target support during implementation.
Real-provider verification remains deferred until M8 after local acceptance.
