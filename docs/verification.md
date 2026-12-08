# Verification record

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
