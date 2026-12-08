# ADR 0011 - WebDAV and mounts (M3)

Status: **in progress.** M3-1 (row-granular streaming reads) is implemented
(2026-12-08). The namespace operations and locks (M3-2), the WebDAV handler
(M3-3), and the rclone mount tests (M3-4) are not. These are implementation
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
- **rclone** for the mount tests is downloaded from its official release
  into a user-local folder, after checking the published SHA-256. It is used
  only against loopback with local test accounts.

## Slices

| Slice | Content | State |
|---|---|---|
| M3-1 | Row-granular streaming reads | Implemented (section 1) |
| M3-2 | Namespace operations for DAV: atomic overwrite-move, copy, ETags and preconditions, persistent lock table shared with the admin | Not started |
| M3-3 | WebDAV handler: OPTIONS, PROPFIND, GET/HEAD/Range, PUT with explicit finalization, MKCOL, DELETE, MOVE, COPY, PROPPATCH, LOCK/UNLOCK; DAV-1 to DAV-5 regression tests | Not started |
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
  handler (M3-3) must bound concurrent GETs, so that total read memory is
  bounded too.
- Fetching the next window still waits for the current window's decode;
  decoding is not overlapped with fetching, only with sending.
