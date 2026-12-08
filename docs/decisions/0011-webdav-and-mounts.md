# ADR 0011 - WebDAV and mounts (M3)

Status: **in progress.** M3-1 (row-granular streaming reads), M3-2
(namespace operations and persistent locks), and M3-3 (the WebDAV handler)
are implemented (2026-12-08). The rclone mount tests (M3-4) are not, and no
real WebDAV client has been run against the handler yet. These are implementation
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

## Slices

| Slice | Content | State |
|---|---|---|
| M3-1 | Row-granular streaming reads | Implemented (section 1) |
| M3-2 | Namespace operations for DAV: atomic overwrite-move, copy, ETags and preconditions, persistent lock table shared with the admin | Implemented (section 2) |
| M3-3 | WebDAV handler: OPTIONS, PROPFIND, GET/HEAD/Range, PUT with explicit finalization, MKCOL, DELETE, MOVE, COPY, PROPPATCH, LOCK/UNLOCK; DAV-1 to DAV-5 regression tests | Implemented (section 3) |
| M3-4 | rclone mounts on Linux over loopback TLS; the M3 gate | Not started; Windows deferred |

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
- The values are defaults, not tuning: no throughput or latency was
  measured, and the localdisk backend has no network latency.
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
4. Any failure abandons every staged version; recovery at the next open
   repeats what cannot be done at once.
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
| DELETE | Deletes the subtree; `Depth` must be infinity if given. `If-Match` is checked just before. |
| COPY, MOVE | `Overwrite: T` (the default) replaces atomically; `F` onto an existing path is 412. COPY takes depth 0 or infinity, MOVE only infinity. Onto itself or into its own subtree is 403. `If-Match` on the source is checked just before. COPY re-encodes onto every host (owner decision). 201 or 204. |
| PROPFIND | Depth 0 or 1. Depth infinity, or no `Depth` header, is 403 with `propfind-finite-depth`. `allprop`, `propname`, or named properties; unknown ones are 404 in their own propstat. |
| PROPPATCH | 207 with 403 for every property: nothing is stored, and nothing is reported as stored. |
| LOCK | Depth 0 or infinity; `Timeout: Second-N` or `Infinite`, clamped to 1 s .. 1 h. 201 when an empty file was created for the lock, otherwise 200. A conflict is 423 with `no-conflicting-lock`. An empty body refreshes the lock whose token is in `If`. |
| UNLOCK | `Lock-Token` header. Another credential's lock is 403; a token that does not apply is 409 with `lock-token-matches-request-uri`. |

Live properties: `creationdate`, `displayname`, `getcontentlength`,
`getcontenttype` (always `application/octet-stream`), `getetag`,
`getlastmodified`, `lockdiscovery`, `resourcetype`, `supportedlock`.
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
| XML body over 64 KiB | 413 |
| Anything else (metadata corruption, internal errors) | 500, logged without request data |

**XML.** quick-xml 0.42 (MIT), without default features. Requests are
read with its namespace-resolving reader into a small tree: DOCTYPE is
refused (so no entity expansion), at most 32 levels and 2,000 elements, a
body of at most 64 KiB. Replies are written directly with escaping. A
depth-1 PROPFIND is streamed: the members come 500 per page, each page from
its own read transaction.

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
  server ran (tested). If the handler's future is dropped instead (for
  example, aborted after the shutdown drain timeout), the staged version
  stays until the next `Pool::open`, whose recovery abandons it and deletes
  its objects. Nothing reconciles staged uploads while the server runs.
- **No body or idle timeout on `/dav`.** A slow upload or download holds
  one of the 256 connections for as long as it moves.
- **Not atomic with the operation:** `If-Match` and `If` conditions on
  DELETE, MOVE, and COPY are checked just before the operation, not inside
  its transaction. Only PUT's conditions are pinned into the commit.
- **No single snapshot:** the pages of a depth-1 PROPFIND reflect separate
  committed states.
- **No real client has been run:** dead properties (Windows sends
  PROPPATCH for file times), lock-before-PUT flows (Finder, Office), and
  the 403 on depth-infinity PROPFIND are untested with clients. rclone on
  Linux is M3-4; Windows waits for the owner.
- A GET with no content (directory) is 405 rather than an HTML index; the
  browser UI is the admin pages.
- GETs waiting for a read permit wait without a deadline. Their number is
  bounded by the connection limit.

