# ADR 0011 - WebDAV and mounts (M3)

Status: **accepted; M3 complete.** The owner accepted the M3 gate on
2026-12-10, including the documented limits in sections 3-5 and
`docs/access-and-mounting.md` section 6. M3-1 (row-granular streaming reads), M3-2
(namespace operations and persistent locks), and M3-3 (the WebDAV handler)
are implemented (2026-12-08). M3-4 is implemented (2026-12-09): rclone
v1.76.0 mounts over loopback TLS pass 15 gate tests on Linux and 13 on
Windows 11 with WinFsp, the Windows client reaching the server in WSL2
(section 4). The server's own test suite passes on Windows (325 tests, run
by the owner). A mount against a server running on Windows is untested.
M3-5 (2026-12-10) makes DELETE, MOVE, and COPY preconditions atomic and
bounds stalled clients on `/dav` (section 5). Its tests passed on Linux,
the server suite passed natively on Windows (owner run, 2026-12-10), and
the 13 Windows mount client cases passed again.
These are implementation
decisions within `docs/access-and-mounting.md` sections 5-6, ADR 0007 (read
path), and ADR 0010 (the `/dav` boundary).

Owner decisions (2026-12-08):
- **Own WebDAV handler on axum, not dav-server.** Four of the six assessed
  dav-server problems (DAV-1 PUT finalization, DAV-2 zero-filled reads,
  DAV-3 overwrite-MOVE, DAV-5 error mapping) sit in its core request paths,
  so an adapter would override or patch most of it. Our handler serves the
  methods we support directly from the namespace and the pool. DAV-6
  (dav-server's advisory) does not apply. DAV-1 to DAV-5 stay as behavior
  gates for our handler.
- **Persistent locks.** WebDAV locks are stored in SQLite with their
  timeouts and survive a restart. Browser and admin writes check the same
  locks. rclone does not lock; the Windows WebDAV client, Finder, and Office
  over them do.
- **Replacing directories** (M3-2): a MOVE or COPY with `Overwrite: T`
  replaces whatever exists at the destination, file or directory, atomically
  in one transaction (RFC 4918 behavior). Chosen over refusing directory
  destinations, and over allowing only same-kind replacement.
- **Lock binding** (M3-2): a lock token works only for the device or session
  that created it; revoking or expiring that credential releases its locks;
  the owner's browser session can break any lock; timeouts are capped at one
  hour. Chosen over binding locks to the owner as a whole, and over having no
  manual break.
- **XML** (M3-3): the quick-xml crate, not a hand-written parser.
- **Write hosts** (M3-3): until mirror policy exists (M5), PUT and COPY
  write new versions to every host; a host that cannot be placed is
  skipped, and one complete host is still required.
- **PUT without a length** (M3-3): refused with 411. A PUT must carry
  `Content-Length` or `X-Expected-Entity-Length`; chunked uploads of unknown
  length are not staged.
- **Audit tools** (M3-3): cargo-deny 0.22.3 and cargo-audit 0.23.0 are
  installed on the Arch Linux machine (`cargo install --locked`).
- **rclone** for the mount tests is downloaded from its official release
  into a user-local folder, after checking the published SHA-256. It is used
  only against loopback with local test accounts.

Owner decisions (2026-12-09, M3-4; section 4):
- **Case-variant changes are refused (409).** A write, delete, or move that
  names an existing entry in another case than it is stored with is
  refused; reads stay case-insensitive. This amends ADR 0003 section 3 for
  changes. Chosen over Windows semantics (the change goes to the existing
  entry), which silently replaced or deleted another file for a
  case-sensitive Linux mount.
- **rclone's cleanup DELETE is refused for 30 s.** After a PUT by a
  credential fails or is cut off, a DELETE of the same path by the same
  credential is refused (409) while the version that PUT tried to replace
  is still current. Chosen over accepting the loss until a trash exists.
- **Documented setup:** `--vfs-cache-mode full` with rclone's default
  write-back (5 s), `--vfs-case-insensitive`, and `--webdav-encoding` for
  the refused characters (`docs/access-and-mounting.md` section 6). Chosen
  over `full` alone and over `off`.
- **`add-local-account` command** now, so the owner can try a mount by hand
  with local folders as accounts. Chosen over waiting for the M4 admin UI.
- **Windows client tests on this machine's Windows host:** the owner
  installs WinFsp; rclone for Windows is downloaded as above. Chosen over
  keeping Windows deferred.

## Slices

| Slice | Content | State |
|---|---|---|
| M3-1 | Row-granular streaming reads | Implemented (section 1) |
| M3-2 | Namespace operations for DAV: atomic overwrite-move, copy, ETags and preconditions, persistent lock table shared with the admin | Implemented (section 2) |
| M3-3 | WebDAV handler: OPTIONS, PROPFIND, GET/HEAD/Range, PUT with explicit finalization, MKCOL, DELETE, MOVE, COPY, PROPPATCH, LOCK/UNLOCK; DAV-1 to DAV-5 regression tests | Implemented (section 3) |
| M3-4 | rclone mounts over loopback TLS; the M3 gate | Implemented: Linux and Windows clients (section 4); server tests pass on Windows; gate accepted 2026-12-10 |
| M3-5 | Follow-up: preconditions pinned into DELETE, MOVE, COPY; body, write-stall, and read-slot limits on `/dav` | Implemented (section 5); server tests pass on Linux and Windows; Linux and Windows mount clients pass |

## 1. Row-granular streaming reads (M3-1)

This replaces the whole-object read of ADR 0007 section 3. The M1b-4 path
downloaded k whole shard objects per touched stripe, about 96 MiB at the
default 3+2 geometry, before its first byte, and did not overlap stripes.

**Windows:**
- A read walks its range in windows of `read_window_frames` frames (default
  16, that is 1 MiB of plaintext; at most 256). Windows count from the
  stripe start and never cross a stripe.
- Per stripe, k sources are chosen, data indexes first and hosts in id
  order. Each source's 112-byte header is fetched once with a ranged get and
  compared with the expected identity before any rows are read. A header
  that does not match drops that copy on arrival.
- Per window, each source fetches with one ranged get only the rows holding
  the window's frames (`VersionIdentity::rows_for_range`). Rows the previous
  window already fetched are kept: a frame that straddles two windows'
  rows is fetched once.
- The existing decoder (`decode_stripe_range`) runs on a blocking worker
  over readers that expose just the header and those rows. It still
  authenticates every frame before releasing its plaintext. A read outside
  the fetched rows is an internal error, never treated as shard damage.

**Read-ahead:**
- Fetching and decoding run ahead of the sink through a channel of
  `read_ahead` windows (default 2, at most 16), so the next windows download
  while one is being sent.
- Both halves run in the caller's task (`try_join`); nothing is spawned but
  the blocking decode of one window. A producer error ends the read at once,
  dropping queued windows; a sink error stops the producer.
- Memory per read is about `(read_ahead + 2)` windows of plaintext plus, per
  source, the window's rows and one more. At the defaults (3+2) that is about
  4 MiB plus 3 × 7 rows of 64 KiB, about 5.3 MiB.

**Failures:**
- A copy whose header or row fetch fails, or returns the wrong length, is
  dropped and replaced by another copy or index, also partway through a
  stripe. The replacement fetches its header and the current window's rows.
- A decode error that names an index (identity mismatch, truncation) drops
  that source.
- An unattributed error (frame authentication, padding, codec) still
  triggers the whole-object check of ADR 0007: the current sources' whole
  objects are downloaded to staging and checked against their trailer MACs.
  This is the only place a read still uses staging, and a healthy pool never
  takes it.
- As before, the sink holds at most a verified prefix after an error.

**Measured in tests** (3+2, synthetic local accounts):
- A 1-byte or 4 KiB read fetches 3 headers and one row per source (196,944
  bytes), or two rows when the frame straddles them (393,552 bytes). The old
  path fetched whole objects of the stripe.
- Before the first byte reaches the sink, a 3 MiB file in 16-frame stripes
  and one in a single 48-frame stripe fetched the same 590,160 bytes (window
  of 4 frames).
- With the sink blocked, a 4 MiB read stopped fetching at 1,179,984 bytes
  (read-ahead 2, window of 4 frames), and fetching had continued past the
  first window, so downloads overlap sending.

**Open points:**
- The values are defaults, not tuning. Measured in M7-3 on local folders
  (`docs/verification.md`). Windows are fetched one after the other, so with
  accounts that all need a time T per request a read gets at most 1 MiB per T.
  To be tuned with real providers in M8.
- Since M7-3 a source that takes 200 ms or more, and four times as long as the
  fastest one of its window, is replaced after that window while a copy on
  another account is left: a read waits for a late account about once, not once
  per window. A read of a single window gains nothing.
- The number of reads running at once is not bounded here. The WebDAV
  handler bounds concurrent GET bodies (section 3).
- Fetching the next window still waits for the current window's decode;
  decoding is not overlapped with fetching, only with sending.

## 2. Namespace operations and persistent locks (M3-2)

**Actors.** Every namespace change now runs for an `Actor`:
- the fence to re-check inside the write transaction;
- the credential that may hold locks;
- the lock tokens the request submits.

`Grant::actor(tokens)` builds one from an authenticated request.
`Actor::system()` (command line, tests) has no fence and holds no locks.
The existing methods (`create_dir`, `move_node`, `delete`,
`commit_version`, `Pool::commit`) act as the system, so they honor locks
too.

The fenced variants are:
- `create_dir_as`, `move_node_as`, and `delete_as`;
- `Pool::commit_as` and `Pool::copy`.

They close the M2-1 gap: a credential revoked between authentication and
a mkdir, move, or delete now stops it. `Namespace::commit_version` stays
metadata-only and unfenced, so no client path reaches it (ADR 0007
section 5).

**Locks** (migration 0007, `src/namespace/locks.rs`):
- **Kind and token.** Exclusive write locks, depth 0 or infinity. The token
  is `urn:uuid:` plus a random version-4 UUID. The client's owner text is
  stored verbatim (at most 4 KiB) and carries no authority.
- **Liveness.** A lock is live while it has not expired, its root node is
  live, and its credential is neither revoked nor expired. This is checked
  on every read, so device revocation, logout, password reset, and restore
  (which revokes every credential) release locks without touching the lock
  table. Dead rows are pruned when a lock is created.
- **Timeouts.** Clamped to 1 s .. 1 h; `Infinite` gets 1 h. Expiry is
  wall-clock time and persists across a restart. At most 1,000 locks are
  live at once, which bounds the cost of every check.
- **Lock on an unmapped path.** It creates an empty file in the same
  transaction (RFC 4918 section 7.3).
- **Conflicts.** A new lock conflicts with any live lock covering its node
  (or, at depth infinity, any lock below it), whoever holds it.
- **Refresh and unlock** need the holder and a path inside the lock's scope.
  `break_lock` needs an owner session; a device never may.
- **Discovery.** `locks_covering(path)` serves lock discovery; `live_locks()`
  serves the admin view.

**What each change checks**, in its own write transaction. A lock applies
when it is on the node, or is a depth-infinity lock on an ancestor; for a
subtree, also any lock rooted below it.

| Change | Locks that must be satisfied |
|---|---|
| mkdir, new file | the parent (its membership changes) |
| commit to an existing file | the file |
| delete | the parent and the whole subtree |
| move | both parents, the source subtree, a replaced destination subtree |
| copy | the destination parent and a replaced destination subtree; the source is only read |

The actor satisfies a lock only by submitting its token and being its
holder. A depth-0 lock on a collection protects its membership, not its
members' content. Locks do not move with their node (RFC 4918 section
9.9.4): a move or delete removes the locks rooted in the moved or deleted
subtree. A node moved into a locked collection falls under its lock.
`check_writable` is a read-only preflight, so a PUT can fail before
uploading its body; the commit checks again.

**Replacement** (`MoveMode::Replace`):
- It replaces a file or directory with a file or directory. In one
  transaction it tombstones the destination subtree (versions retained) and
  moves the source.
- A destination that contains the source is refused
  (`DestinationContainsSource`), as is a move into the source's own
  subtree.
- `MoveMode::ReplaceFile` keeps its file-onto-file meaning.

**COPY** (`Pool::copy`). A copy is a new logical node, never shared
versions or shards (docs/namespace-and-mirrors.md section 7).
1. One read transaction snapshots the source (at most 10,000 nodes) and
   preflights the actor's fence and the destination, so refused copies
   transfer nothing.
2. Each file's committed version is streamed through the verified read
   path into `Pool::write` over a 256 KiB pipe and becomes a new staged
   version with its own salt and objects, on the hosts the caller names.
   Mirror policy (M5) will choose them later.
3. One write transaction re-checks the fence, replaces the destination if
   allowed, creates the directories, and commits every file with the
   complete-host rule. A copied directory therefore appears whole or not
   at all.
4. Any failure abandons every staged version; `Dav::cleanup` (section 5)
   or recovery at the next open repeats what cannot be done at once.
5. A source file changed during the copy is copied as snapshotted. Depth 0
   copies a directory without its members.

**ETags and preconditions:**
- A file's strong ETag is `"<version id>.<commit ms>"`. The commit time
  guards against an id issued again after a metadata restore rolls the
  sequence back. Directories have none.
- `CommitPrecondition::Matches(ETag)` maps `If-Match`; `MustExist` maps
  `If-Match: *`; `MustNotExist` maps `If-None-Match: *`.
- All are evaluated inside the commit transaction.

**Open points for M3-3:**
- `If-None-Match` with a specific ETag on PUT, and ETag conditions on
  DELETE/MOVE/COPY sources, are not mapped to atomic preconditions. The
  handler must either refuse them or define their check.
- Parsing the `If` header (tagged lists, `Not`, ETag conditions) into
  submitted tokens and the 412 rules is the handler's job; the namespace
  only takes the token list.
- Lock checks load every live lock, plus one ancestor query per lock when a
  subtree is in scope. That is bounded by the 1,000-lock cap, not
  measured under load.
- The lock owner text is stored verbatim. The handler must parse the
  client's `owner` element and write it back as well-formed, escaped XML in
  lock discovery, never splice the stored text in raw.
- A copy holds no lock on its source while transferring. Concurrent changes
  produce a copy of the snapshot, never a mixed file.

The M3-2 open points are settled in section 3: ETag conditions on PUT are
pinned into the commit, those on DELETE/MOVE/COPY are checked just before
the operation, the handler parses the `If` header, and lock owners are
re-serialized.

## 3. The WebDAV handler (M3-3)

**Where.** `src/http/dav/`:
- `mod.rs`: dispatch, the methods, and the error map;
- `xml.rs`: request parsing and multistatus writing;
- `href.rs`: request paths, hrefs, and `Destination`;
- `ifheader.rs`: the `If` header;
- `body.rs`: the upload reader and the download stream.

The router serves `/dav`, `/dav/`, and `/dav/{*rest}` behind the M2-2
guard. These routes have no browser deadline and no form body limit. `serve`
opens the pool with the data key and recovers the previous run first.
Without a data key (`init-keys` not run), `/dav` answers 501 after
authentication and the rest of the server works.

**Compliance.** `OPTIONS` answers `DAV: 1, 2`. Locks are exclusive write
locks; a shared `LOCK` gets 412. Dead properties are not stored.

**Paths:**
- The request path is percent-decoded segment by segment. An encoded `/`
  is refused (400); every name must pass the namespace naming profile
  (400 otherwise); empty segments collapse.
- Hrefs in replies are percent-encoded, and collections end in `/`.
- A `Destination` must be http(s) with the authority the client addressed
  (`Host`, else the request target's authority) and lie under `/dav`;
  otherwise 502. A
  path-only `Destination` is on this server.

**Methods:**

| Method | Behavior |
|---|---|
| GET | Pins the current version when the request starts. `If-Match`, `If-None-Match` (304), one byte range (several ranges or a malformed one serve the whole file), `If-Range` by ETag. A collection is 405. |
| HEAD | Like GET, but reads no content and takes no read permit. |
| PUT | See below. 201 for a new file, 204 for a replaced one, with the new ETag. A partial PUT (`Content-Range`) is 400. |
| MKCOL | 201. A body is 415; an existing path 405; a missing parent 409. |
| DELETE | Deletes the subtree; `Depth` must be infinity if given. `If-Match` is pinned into the delete's transaction (M3-5, section 5). |
| COPY, MOVE | `Overwrite: T` (the default) replaces atomically; `F` onto an existing path is 412. COPY takes depth 0 or infinity, MOVE only infinity. Onto itself or into its own subtree is 403. `If-Match` on the source is pinned into the move's transaction, or into the transaction of the copy's snapshot (M3-5, section 5). COPY re-encodes onto every host (owner decision). 201 or 204. |
| PROPFIND | Depth 0 or 1. Depth infinity, or no `Depth` header, is 403 with `propfind-finite-depth`. `allprop`, `propname`, or named properties; unknown ones are 404 in their own propstat. |
| PROPPATCH | 207 with 403 for every property: nothing is stored, and nothing is reported as stored. |
| LOCK | Depth 0 or infinity; `Timeout: Second-N` or `Infinite`, clamped to 1 s .. 1 h. 201 when an empty file was created for the lock, otherwise 200. A conflict is 423 with `no-conflicting-lock`. An empty body refreshes the lock whose token is in `If`. |
| UNLOCK | `Lock-Token` header. Another credential's lock is 403; a token that does not apply is 409 with `lock-token-matches-request-uri`. |

Live properties: `creationdate`, `displayname`, `getcontentlength`,
`getcontenttype` (always `application/octet-stream`), `getetag`,
`getlastmodified`, `lockdiscovery`, `resourcetype`, `supportedlock`. The
live locks are loaded only for `allprop` or a named `lockdiscovery`
(2026-12-21).

**ETag conditions (2026-12-21).** `If-Match` and `If-None-Match` count
every line of the header, not only the first. `If-Match` compares
strongly, so a weak tag never matches; `If-None-Match` compares weakly,
so `W/"x"` matches `"x"` (RFC 9110 section 13.1). Before, a weak tag in
`If-None-Match` on PUT did not stop the overwrite. A namespace in a
request body is kept as its text (`&amp;` is `&`), and written back
escaped once.
Directories have no length, type, or ETag. The lock owner is parsed from
the request and re-serialized when shown; text that does not parse is shown
escaped.

**PUT, the finalization boundary (DAV-1):**
1. Refuse a missing length (411) and a partial PUT.
2. Stat the target and evaluate `If-Match`/`If-None-Match`. A condition
   that holds is pinned into the commit: `Matches(current ETag)`, or
   `MustNotExist` when nothing exists. The commit then fails if the file
   changed during the upload.
3. `check_writable`: locks and the credential's fence, so a refused PUT
   uploads nothing.
4. `Pool::write` streams the body to every host. A body shorter or longer
   than declared, or a body error, aborts the write and abandons its staged
   version (400).
5. `Pool::commit_as` publishes in one transaction. It re-checks the fence
   (revocation at final commit), the locks, the pinned precondition, and the
   complete-host rule. If the commit fails, the staged version is
   abandoned. The reply is sent only after the commit.

**GET, no fabricated bytes (DAV-2):**
- A semaphore bounds GET bodies being streamed at once (default 16, about
  5.3 MiB each at the default read settings, so about 85 MiB). Further GETs
  wait for a permit, which is held until the body is finished or dropped.
- The body is a stream that drives `Pool::read` itself through a 64 KiB
  pipe. No task is spawned, a slow client slows the read, and a dropped
  response cancels it.
- **Revocation (2026-12-21):** every `DavOptions::revocation_check`
  (60 s), the download checks its credential. Once it is revoked or past
  its absolute expiry, the body ends with an error. An owner session's
  idle limit does not end a download in progress. The check runs only
  while the client reads; a client that stopped reading is ended by the
  stall limit (section 5).
- The first window is read and verified before any header is sent, so
  content that cannot be read now gets a status (DAV-5), not a cut body.
- A failure after the headers ends the body with an error. Hyper then
  aborts the connection (the server speaks only HTTP/1.1), and the client
  receives fewer bytes than `Content-Length`. On loopback TLS, the hyper
  client saw a body error caused by the peer closing without TLS
  `close_notify`, so the truncation is detectable. Only verified plaintext
  is ever sent.

**The `If` header** (RFC 4918 section 10.4) is parsed up to 8 KiB:
tagged and untagged lists, `Not`, lock tokens, and entity tags. Some list
must hold for its resource, otherwise 412. A token condition holds when a
live lock covering that resource has the token; an ETag condition holds
when it equals the file's current ETag. A list tagged with a resource on
another server never holds. The tokens a request names (outside `Not`)
become its `Actor`'s tokens. A token is a lock reference, not a
credential: only the lock's own device or session can use it.

**Error map** (docs/access-and-mounting.md section 5; DAV-5):

| Condition | Status |
|---|---|
| Missing target, also under a missing or file parent | 404 |
| Missing parent of something being created | 409 |
| Locked | 423 with `lock-token-submitted` |
| ETag or `If` precondition failed; `Overwrite: F` onto an existing path | 412 |
| Read-only device; another credential's lock; root, self, or ancestor moves | 403 |
| Credential revoked or expired by the time of the commit | 401 with a Basic challenge |
| Fewer than k verified shards; no host can hold every shard; 1,000 live locks | 503 with `Retry-After: 30` |
| No host can be placed; staging failure; copy beyond 10,000 nodes | 507 |
| Body length mismatch or body error; malformed XML, `If`, or path | 400 |
| XML body over 64 KiB or over a limit below | 413 |
| Anything else (metadata corruption, internal errors) | 500, logged without request data |

**XML.** quick-xml 0.42 (MIT), without default features. Requests are
read with its namespace-resolving reader into a small tree: DOCTYPE is
refused (so no entity expansion), at most 32 levels and 2,000 elements, a
body of at most 64 KiB. Element names, with the namespace counted for every
element that uses it, take at most 16 KiB in all: replies repeat them, so
one long namespace could otherwise turn a short body into gigabytes. Names
and characters that XML does not allow get 400. Replies are written directly
with escaping. A depth-1 PROPFIND is streamed: the members come 500 per page,
each page from its own read transaction, or fewer when the requested
property names would take more than 1 MiB in a page.

**A compiler constraint met here.** The axum handler future must be
`Send`. `Pool::read` failed rustc's higher-ranked `Send` check: per-source
futures created by closures inside a buffered stream (the rust-lang/rust
#64552 family), together with the async-closure transactions. The read
path now builds those futures with methods before buffering them, and its
transaction is a separate method (`read_plan`). Behavior and bounds are
unchanged; the pool tests pass unchanged.

**Open points:**
- **A PUT whose connection drops mid-upload:** on loopback TLS the broken
  body reached `Pool::write`, which abandoned its staged version while the
  server ran (tested). If the handler's future is dropped instead, see
  "Dropped handlers" in section 5 (settled 2026-12-21, issue #12).
- **Settled in M3-5 (section 5):**
  - stalled bodies and stalled downloads on `/dav`;
  - the read-slot wait;
  - `If-Match` and `If` ETag conditions on DELETE, MOVE, and COPY, which
    are now pinned into the operation.

  Still open: a client that keeps sending a little within every idle
  limit holds a connection (it needs a device credential), and tagged `If`
  conditions on another resource stay checked just before the
  operation.
- **No single snapshot:** the pages of a depth-1 PROPFIND reflect separate
  committed states.
- **No real client has been run:** dead properties (Windows sends
  PROPPATCH for file times), lock-before-PUT flows (Finder, Office), and
  the 403 on depth-infinity PROPFIND are untested with clients. rclone on
  Linux and Windows ran in M3-4 (section 4); neither sends LOCK or
  PROPPATCH.
- A GET with no content (directory) is 405 rather than an HTML index; the
  browser UI is the admin pages.

## 4. rclone mounts (M3-4)

The first real client. `tests/mount.rs` runs the server in the test
process: local accounts, loopback TLS with the generated certificate, and a
device credential. A real `rclone mount` (FUSE) runs against `/dav/`, the
tests use the mount with ordinary file operations, and they check what the
server committed through its own namespace. The tests are `#[ignore]`d.
They need `/dev/fuse`, `fusermount3`, and `CLOUDE_POOL_RCLONE` naming an
rclone binary; without the variable they fail instead of passing.
`CLOUDE_POOL_MOUNT_DEBUG` logs rclone's requests. rclone v1.76.0
(linux-amd64, official release, SHA-256 checked against rclone.org and the
GitHub release) passes all 15 on WSL2 Ubuntu 24.04.

**What rclone does that the earlier tests did not:**
- **Upload length:** each upload is one PUT with `Content-Length`, from the
  cache or, with `--vfs-cache-mode off`, streamed during the writes. No
  chunked PUT (411) occurred.
- **Directory requests:** `PROPFIND` always carries `Depth: 0` or `1`.
  rclone sends `MKCOL` for a directory that already exists; the 405 that
  answers it is what RFC 4918 prescribes, and rclone carries on. No LOCK
  and no PROPPATCH were sent.
- **Cleanup DELETE.** After any failed or cancelled PUT, rclone's WebDAV
  backend waits about 1 s and deletes the target path, to remove a partial
  upload, and ignores the answer. This server never publishes a partial
  upload, so that DELETE removed the version the PUT tried to replace.
  Tested: an overwrite refused with 507 (accounts too small) deleted the
  old file, and rclone repeated PUT and DELETE every few seconds. It also
  happens when rclone cancels its own upload, for example when the file is
  saved again. Fixed by the owner's decision above:
  `src/http/dav/failed.rs` remembers the version a failed PUT tried to
  replace, keyed by credential and path. The record is in memory, bounded
  to 4096 entries, and lasts 30 s. A drop guard records it, so a handler
  dropped with its connection counts as a failure. A matching DELETE gets
  409, and a successful PUT clears the record.
- **Case-sensitive names.** A default Linux mount lets a user create
  `Readme.md` beside `README.md`. The server resolved the PUT to
  `README.md` and replaced it, and rclone's cleanup DELETE of `Readme.md`
  then deleted `README.md`. Fixed by the owner's decision above:
  `Name::spelled_as` (equal up to Unicode normalization, not up to case) is
  checked in the write transactions:
  - commit, create-directory parent, MOVE source and destination, COPY
    destination, and DELETE (`resolve_spelled`);
  - before a PUT's upload as well (`Namespace::check_write_spelling`), so a
    refused name does not cost the whole body on every retry.

  A case-only rename of the same entry stays allowed. With
  `--vfs-case-insensitive` the mount itself treats case variants as one
  file and sends the stored name, so the refusal never shows.
- **Refused characters.** `? * : " < > | \` and a trailing dot or space are
  refused (400). rclone accepts them locally and retries the upload
  forever. With `--webdav-encoding` they are stored as full-width
  look-alikes (`a？b.txt`) and shown as typed. Windows device names
  (`CON.txt`) have no encoding and stay pending in the client.
- **Write-back races.** With `--vfs-write-back 0s`, renaming a small file
  in the instant its upload finished left the new content under the
  temporary name on the server (3 of 3 runs). rclone did not send the
  MOVE. With the default 5 s, the rename came first (3 of 3). A rename
  during a long upload cancels it and uploads again under the new name
  (tested with 96 MiB).
- **Retries are quiet.** 423 and connection errors are retried inside the
  backend about 10 times, at debug log level only, before the VFS logs a
  failed try. A held lock therefore delays an upload instead of failing it.
- **Cache identity.** rclone names its cache folder after the remote's
  settings, including the obscured password, which is randomized. A config
  re-created for each mount hides the previous mount's pending uploads; a
  saved config keeps them.
- **No cache:** with `--vfs-cache-mode off`, `close()` returns after the
  server's answer: committed, or EIO for a refused commit (about 11 s,
  after rclone's internal retries). `std::fs::write` drops that error,
  because Rust ignores `close()` errors; the test uses coreutils `cp`.

- **Refused uploads were answered with a reset.** The server refuses a PUT
  that cannot be placed (507), a read-only device (403), or a refused name
  (409) before reading its body, and hyper then closed the connection with
  the body unread. Closing with unread data is a TCP reset, which can
  discard the answer before the client reads it. curl on Linux loopback saw
  "Broken pipe" instead of the 507 in one of two tries. rclone.exe on
  Windows, through WSL2's localhost forwarding, never saw an answer and
  hung for minutes (3 of 3 runs). The fix is `src/http/linger.rs`, a
  lingering close as in nginx and Apache: after an authenticated refusal of
  an upload, the server reads and discards the rest of the body, at most
  30 s in total and 5 s without data, then answers. It does not do this when
  the client waits for `100 Continue` and nothing was read yet, or for
  unauthenticated requests. Implementation decision (not asked): the bounds
  are nginx's defaults.

**Windows client** (`tests/mount/windows.rs`): rclone.exe (v1.76.0
windows-amd64, SHA-256 checked as above) with WinFsp on the Windows 11 host
of the WSL2 machine. It reaches the in-process server in WSL2 over loopback
TLS through WSL2's localhost forwarding; nothing leaves the machine. WSL
cannot open a WinFsp mount point, so every file operation runs in Windows
PowerShell 5.1 with Windows' file semantics. rclone.exe is started with
its credentials in `WSLENV`, not on its command line, and stopped through
its authenticated remote control (`core/quit`, loopback). What differs from
Linux:
- **Close is never a commit, even without a cache.** With
  `--vfs-cache-mode off`, close returned before the commit. A commit
  refused by another client's lock was not reported to the application:
  the write returned success after 0.6 s while the server kept the old
  version. WinFsp's cleanup and close cannot return errors.
- **Deletes cannot fail visibly.** WinFsp deletes when the last handle
  closes. A read-only device's delete looked successful in PowerShell, the
  server refused it (403), and the file was listed again once the
  directory cache expired. mkdir and rename were refused visibly.
- **No case-only rename.** rclone's case-insensitive Windows mount refuses
  `README.md` to `Readme.md` as an existing name (`ren`, as Explorer
  calls it; .NET's `File.Move` refuses it before asking). Two renames
  through another name work, and the server follows them.
- **Case variants** are the same file, as on the server: writing
  `readme.MD` replaced `README.md`'s content and kept its stored name.
- **Encoded names.** A full-width `？` typed on Windows is stored as
  `a‛？b‛＊c.txt` (rclone escapes a replacement character that was typed as
  such). The name a Linux client stores for `a?b*c.txt` (`a？b＊c.txt`)
  shows on Windows with Private Use Area characters (`a\u{f03f}b...`,
  usually drawn as boxes). The names stay distinct and reversible, but not
  equal across systems.
- **Revocation:** rclone.exe asks the server before serving a cached file,
  so the revoked mount refused it (I/O error). The plaintext stays in its
  cache folder on disk.
- **Save patterns** all end with the new version under the original name:
  Word's (temporary file, original renamed to a backup, temporary renamed,
  backup deleted), `ReplaceFile` (`[IO.File]::Replace`), and
  `Move-Item -Force` over an existing file.
- **Throughput** through the forwarding: 200 MiB copied in and committed in
  about 20 s; copied back out and checked in about 22 s.

**Gate tests** (`tests/mount.rs`, Linux):
- Directories: nested and empty directories survive a server restart.
- Cache and commit:
  - close is not a commit; a pending upload survives unmount and remount
    with the same cache;
  - without a cache, close waits for the commit and reports its failure.
- Edits and renames:
  - saving through a temporary file and rename (editor and backup-file
    patterns) replaces the file;
  - a rename during an upload restarts it and commits nothing early.
- Names: Unicode, encoded and case-variant names follow the server rules
  with the documented options; without the case option, a case variant
  never replaces or deletes the file.
- Large files: 200 MiB plus 12,345 bytes round-trips; reads at stripe
  boundaries through a mount without a cache match.
- Two clients: each sees the other after its directory cache expires;
  concurrent writes of one file leave one whole version.
- Locks: another credential's lock holds uploads back, also across a
  restart, until released.
- Outages:
  - writes during a server outage are uploaded after it;
  - with an expired directory cache, creating a file fails at once with
    EIO.
- Failures:
  - an overwrite refused for space keeps the previous version through
    rclone's ten cleanup DELETEs;
  - a client killed mid-upload leaves the old version, and its partial
    upload is abandoned.
- Credentials:
  - a revoked device reads nothing new and changes nothing; its cached
    bytes stay readable on that machine;
  - a read-only device changes nothing on the server.

**Gate tests** (`tests/mount/windows.rs`, Windows client, 13): the Linux
gate's scenarios with Windows operations, except the case-sensitivity
test. Two differ: the no-cache test asserts that a refused commit is not
reported, and the read-only test asserts that a refused delete comes back.
One more runs a Windows and a Linux client side by side.

**Open points:**
- **Windows server:** its test suite passes on Windows (owner run,
  2026-12-09), but no mount has been made against a server running on
  Windows; the Windows client tests used the server in WSL2.
- **Windows tells applications less:** without a cache, refused commits
  are not reported, and refused deletes look done. Only the server's state
  and rclone's log show them.
- **Rare hang after an unmount on Linux:** rclone did not exit within 30 s
  of `fusermount3 -u` in two of fifteen parallel full runs (once with two
  mounts at the same moment). Its goroutine dump shows the FUSE loop still
  waiting in `read()` on `/dev/fuse`, so the kernel had not ended the FUSE
  connection: something else still referred to the unmounted file system.
  On this WSL2 machine `/` is a private mount (no propagation), so a mount
  namespace that a service creates while a test mount exists would keep
  its own copy after the unmount. That fits, but is not confirmed. The
  harness now lists the processes still referring to the mount if it
  happens again. Server state was correct in every case.
- **Pending uploads die silently:** a refused name (`CON.txt`), or a
  read-only or revoked device, leaves the file pending in the client
  forever. Only rclone's log says so; nothing reaches the application,
  whose close succeeded.
- **The cleanup guard is a heuristic for one client's behavior.** A real
  delete by the same device within 30 s of its failed upload of that file
  is refused once and must be repeated. Other clients' cleanup behavior is
  unknown.
- **Revocation:** cached content stays readable on the revoked machine.
  This is rclone's cache, not a server failure.

## 5. Follow-up: atomic preconditions and stall limits (M3-5)

Implemented 2026-12-10 (plan: `docs/plans/m3-5-preconditions-and-timeouts.md`;
evidence: `docs/verification.md`). No schema, storage-format, or
dependency change. The tests use tokio's `test-util` feature, a feature of
the existing tokio dependency; `Cargo.lock` is unchanged.

**Preconditions pinned into the operation.**
- **`NodePin` (`src/namespace/mod.rs`).** It records the node, and its
  current version, that a condition was evaluated against. It is checked
  right after the path is resolved, inside the operation's transaction.
  A different node at the path, or a different current version, is
  `PreconditionFailed` (412), with nothing changed.
- **New variants.** `Namespace::delete_checked` and `move_node_checked`;
  `delete_as` and `move_node_as` pass no pin. `Pool::copy_checked` checks
  its pin in the transaction that takes the snapshot. The snapshot fixes
  the versions copied, so the copy is of exactly the version that matched,
  even if the source changes while it is re-encoded.
- **The handler** evaluates `If-Match` and the `If` header as before.
  - It pins the node it saw when an `If-Match` holds.
  - It also pins when the `If` list that holds has an ETag condition on
    the request resource.
  - Two checks that saw different states fail with 412.
  - PUT now also pins the `If` header's ETag conditions into its commit,
    as it pinned `If-Match` before.
  - The failed-upload guard on DELETE is unchanged: the version it
    protects can never become current again.

**Stall limits.**

| Limit | Default | Where | On expiry |
|---|---|---|---|
| `DavOptions::body_idle` | 60 s | `BodyReader` (PUT) and the XML bodies of PROPFIND, PROPPATCH, LOCK | 408 with `Connection: close`. A PUT's staged version is abandoned in the request, through the existing broken-body path. |
| `Limits::write_stall` | 120 s | `StallGuard` around each accepted socket (`src/http/stall.rs`) | The connection ends. A download is dropped, which cancels its read and frees its slot. |
| `DavOptions::read_permit_wait` | 30 s | GET waiting for one of the 16 read slots | 503 with `Retry-After: 5` |
| `DavOptions::write_permit_wait` | 30 s | PUT and COPY waiting for one of the 16 write slots (`max_concurrent_writes`) | 503 with `Retry-After: 5`, after the lingering close of a refused upload |

**Write slots (2026-12-21).** A write stages up to k+m shard objects of one
stripe, about 160 MiB at the defaults (ADR 0007), and runs its transfers.
Before, only the 256 connections bounded uploads: about 40 GiB of staging
at worst. Now 16 PUTs and COPYs run at once, about 2.5 GiB. MOVE, MKCOL,
DELETE, and PROPPATCH transfer nothing and take no slot. The slot is held
until the commit or the abandonment ends, and freed when the handler is
dropped.

**Dropped handlers (2026-12-21, issue #12).** hyper drops a handler when
its connection goes away: a client that gives up while the server still
uploads, or the abort after the shutdown drain. Before, the staged version,
its reserved capacity, its uploaded objects, and its stripe files in
staging stayed until the next start.
- A `StagedGuard` names the versions a PUT or COPY has staged and not yet
  committed or abandoned. Dropped, it hands their ids to the pool; dropping
  is never a rollback.
- `Dav::cleanup`, which `serve` runs beside the listener, then abandons
  each version that is still staged, in the write transaction, deletes its
  objects, and removes its staging files, named by version. A version that
  was committed meanwhile is left alone, so a client that gives up just
  after the commit keeps its file.
- An upload's client that goes away is noticed only between stripes: while a
  stripe is being stored, the handler asks for no more of the body, and hyper
  then does not read the connection. The upload ends once those transfers
  are over; account deadlines bound them (ADR 0014 section 2).
- A dropped write's blocking encoder, which outlives the request, removes
  its own stripe files.
- Still left for the next start: a handler dropped while its first
  transaction commits, before the guard knows the version; and work
  handed over during shutdown.

- **Only waiting counts as idle.** `body_idle` counts only time spent
  waiting for the client's data. Time in which the write path does not ask
  for data (backpressure from slow backends) is not charged.
- **Kept-alive connections were already bounded.** hyper 1.13.1 starts
  its header timeout (30 s) when it begins reading a request head,
  including on a kept-alive connection waiting for its next request. A
  test now confirms that an idle connection is closed.
- **Reads are not timed at the socket.** hyper leaves a read pending while
  a handler runs. In a test, one read was pending for most of a 1.6 s
  COPY, so a read timer there would charge the server's own work to the
  client.

  A probe that also timed reads did not cut the COPY off, because hyper
  did not poll the read again when the timer fired. A read timer at the
  socket would therefore act unpredictably; bodies are timed where they
  are read.

**Tests:**
- namespace and pool: stale and replaced pins, and a copy whose source is
  replaced mid-copy;
- the handler: `If` ETag conditions on PUT while another write lands;
  COPY and MOVE with both forms;
- unit tests of `BodyReader`, `StallGuard`, and the pin combination, with
  paused time;
- loopback TLS:
  - a stalled upload (408, the old version kept, nothing staged);
  - a slow but steady upload;
  - a download nobody reads (slot freed, the body cut short);
  - a COPY longer than every limit (not cut off);
  - an idle kept-alive connection (closed);
- rclone on Linux: a mount idle for longer than the header timeout still
  reads and writes.

Mutation checks: with the pin checks removed, or the write limit
effectively off, the matching tests fail.

**Open points:**
- **The idle-mount case runs only with the Linux client.** The 13
  existing Windows client cases passed after M3-5, but there is no Windows
  counterpart of the idle case.
- **The values are defaults in code.** No command-line flag sets them.
