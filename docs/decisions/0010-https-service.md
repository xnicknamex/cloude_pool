# ADR 0010 - The HTTPS service and its authentication boundaries

Status: **implemented as M2-2 and M2-3 (2026-12-08).** These are
implementation decisions within `docs/access-and-mounting.md` sections 1-4,
on top of the auth core (ADR 0009). M2-3 added login rate limits (section 8)
and the log check (section 9). The service runs, but WebDAV (M3) and the full
admin UI (M4) do not exist yet.

Owner decisions:
- **TLS:** use the owner's PEM files when given, otherwise a generated
  self-signed certificate.
- **Licenses:** ISC and BSD-3-Clause are added to the global allowlist in
  `deny.toml`. Both need their notices shipped with binaries.

## 1. Stack (`src/http/`)

| Crate | Version, features | Role |
|---|---|---|
| axum | 0.8.9: `http1`, `tokio`, `form` | Router and middleware; no JSON or query extractors |
| hyper | 1.13.1: `server`, `http1` | HTTP/1.1 connections |
| hyper-util | 0.1.21: `server`, `http1`, `tokio`, `service` | Tokio I/O, timer, tower glue |
| rustls | 0.23.48: `aws_lc_rs`, `prefer-post-quantum`, `std`, `tls12` | TLS 1.2 and 1.3 |
| tokio-rustls | 0.26.6: `aws_lc_rs`, `tls12` | TLS on Tokio streams |
| rcgen | 0.14.12: `aws_lc_rs`, `pem`, `crypto` | Generating the self-signed certificate |
| base64 | 0.23.1 | Decoding HTTP Basic credentials |
| serde, serde_urlencoded | 1.0.229, 0.7.1 | Form fields |

Tokio gains the `net` and `signal` features. tower 0.5.3 (`util`, already
built for axum) puts the peer address into each request (M2-3); hyper's
client and http-body-util are dev-dependencies for the tests.

**Crypto provider: aws-lc-rs, not ring.**
- rustls 0.23.48 deprecates its ring provider because it has no
  post-quantum key exchange.
- With aws-lc-rs, rustls prefers the hybrid X25519MLKEM768 key exchange, and
  a test asserts that it is negotiated.
- aws-lc-sys 0.47.0 is licensed ISC, Apache-2.0, MIT, and BSD-3-Clause (the
  MIT-0 term is one choice among alternatives). There is no OpenSSL license
  term, so it passes the allowlist above.
- On Linux it builds with the C compiler that bundled SQLite already needs.
  CMake was installed but not used.
- It is native, unsafe C and assembly, as is any TLS provider. The Windows
  build is untested.

## 2. Listener (`server.rs`)

- **HTTPS only.** There is no cleartext or "development" mode, so there is
  nothing to fall back to after a certificate error.
- **Listen address:** `127.0.0.1:8443` by default. Non-loopback addresses
  are allowed because they are TLS as well.
- **HTTP/1.1 only.** ALPN offers only `http/1.1`. HTTP/2 is not offered
  until there is a reason to add its attack surface.
- **Bounds** (`Limits`):

  | Bound | Default |
  |---|---|
  | Open connections, handshakes included | 256 |
  | TLS handshake | 10 s |
  | Request headers, also between kept-alive requests | 30 s |
  | Headers per request | 64 |
  | Read buffer | 64 KiB |
  | Browser routes per request | 30 s |
  | Form bodies | 16 KiB |
  | Shutdown drain | 10 s |

- **At the connection limit** the server stops accepting, so further clients
  wait in the kernel backlog.
- **Accept errors** (for example, out of file descriptors) back off 100 ms.
- **Shutdown** (SIGINT, SIGTERM) proceeds in order:
  1. Accepting stops.
  2. Open connections are asked to close after their current request.
  3. Connections still open after the drain time are aborted.
  - Aborting a request is never a commit, because handlers commit in single
    transactions.
- **Startup:** `serve` refuses to start before `init-owner`. It prints:
  - where the certificate came from;
  - its SHA-256 fingerprint;
  - the bound address.

## 3. Certificates (`tls.rs`)

**Owner files** (`--tls-cert`, `--tls-key`):
- A PEM chain and a PEM private key, at most 1 MiB each.
- rustls checks that the key matches the certificate. Errors name the file,
  never key bytes.
- Changing the files requires a restart.

**Generated certificate** (without `--tls-cert`):

| Property | Value |
|---|---|
| Key | ECDSA P-256 |
| Validity | From yesterday, for 730 days |
| Key usage | digitalSignature, serverAuth |
| Names | `localhost`, `127.0.0.1`, `::1`, the listen IP if it is specific, and each `--tls-name` |

- **Files** in `<state>/tls/`:
  - `self-signed.key.pem` (0600);
  - `self-signed.crt.pem`;
  - `self-signed.meta`, which records the sorted names and the expiry.
  - The directory is created 0700 if it is missing.
- **Reuse:** the certificate is reused across restarts, so a client trusts
  it once.
- **Replacement:**
  - It is replaced when the names change or within 30 days of expiry. The new
    fingerprint is printed.
  - The metadata file is replaced last. A crash part-way leaves either the
    old pair or a missing or damaged pair, which is then generated again.
- **Refused, not regenerated:** a generated key readable by group or other,
  and an unreadable file. These are the owner's to fix.
- **Clients** trust the certificate file itself (for example rclone's
  `--ca-cert`) or compare the printed fingerprint.
- **Reverse proxy:** a TLS-terminating proxy is not supported yet. No
  forwarded header is read.

## 4. Routing (`mod.rs`): default deny

| Path | Guard | Now |
|---|---|---|
| `/login` (GET, POST) | public | Login form; it shows no pool data |
| `/` | public | Redirect to `/admin/` |
| `/admin`, `/admin/...`, `/logout` | `owner` | Device and session page and its POST actions |
| `/api`, `/api/...` | `owner` | 404 after authentication; nothing is served yet |
| `/dav`, `/dav/`, `/dav/...` (any method) | `dav` | 501 after authentication and the capability check |
| anything else, `/healthz` included | none | 404 |

- Guards are router `layer`s, not `route_layer`s. Authentication therefore
  runs before method-not-allowed answers too.
- There are no CORS headers.

## 5. Authentication boundaries (`guard.rs`)

**Owner guard:**
1. Any `Authorization` header is refused with 403. A device credential never
   administers, even alongside a valid cookie.
2. It requires the `__Host-cp_session` cookie for a live session. When it is
   missing or invalid:
   - pages redirect to `/login`;
   - `/api` answers 401;
   - a stale cookie is cleared.
3. A cookie that appears more than once is not a session.
4. Unsafe methods need a same-origin request and the session's CSRF token.

**DAV guard:**
- **HTTP Basic** with the owner username and a device app password
  (`Auth::device`).
- **No credentials, or invalid, expired, or revoked ones:** 401 with
  `WWW-Authenticate: Basic realm="cloude_pool", charset="UTF-8"`, never a
  redirect.
- **Ambiguous credentials:** 400. This covers two `Authorization` headers,
  and Basic together with the session cookie.
- **Read-only devices** may use GET, HEAD, OPTIONS, and PROPFIND. Any other
  method, unknown ones included, needs write capability, otherwise 403.
- **Device Origin:** a device request with an unsafe method and a foreign
  `Origin` gets 403. Normal clients send no Origin.
- **Owner cookie** (browser DAV): unsafe methods need same-origin and the
  CSRF token in `X-CSRF-Token`.
- **Every request** checks the credential afresh. Writes are fenced again at
  commit (ADR 0009 section 5).

## 6. Sessions, CSRF, and Origin

**Login:**
- A same-origin form POST.
- Success always creates a new session and ends the session the browser
  presented, so the session is rotated.
- All failures give the same 401 page. A busy hasher gives 503 with
  `Retry-After: 1`.

**Cookie:**
- `__Host-cp_session=<64 hex>; Path=/; Secure; HttpOnly; SameSite=Lax;
  Max-Age=<seconds to the absolute expiry>`.
- The 7-day idle limit is enforced on the server.

**Same origin:**
- With `Origin` present, it must equal `https://<Host>`. Comparison ignores
  ASCII case and the default port `:443`.
- Without `Origin`, `Sec-Fetch-Site` must be absent or `same-origin`.
- A missing or duplicated `Host` or `Origin` fails.
- Host comparison is sound for browsers: a cross-site page cannot choose the
  `Host` that the victim's browser sends.

**CSRF token:**
- It is HMAC-derived from the session (ADR 0009).
- It travels in the `X-CSRF-Token` header, or in the `csrf` field of an
  `application/x-www-form-urlencoded` body. The guard buffers such a body
  (at most 16 KiB) and passes it on.
- A JSON body or a duplicated field carries no token.

**Safe methods:** GET, HEAD, and OPTIONS only. GET never changes state.

## 7. Responses

**Every response** carries:
- `Strict-Transport-Security: max-age=31536000`;
- `Content-Security-Policy: default-src 'none'; style-src 'self';
  form-action 'self'; frame-ancestors 'none'; base-uri 'none'` (`style-src`
  since 2026-12-21, issue #4);
- `X-Content-Type-Options: nosniff`;
- `X-Frame-Options: DENY`;
- `Referrer-Policy: same-origin` (`no-referrer` until M7-6: Chrome then sends
  `Origin: null` with our own forms, and every form was refused);
- `Cache-Control: no-store`;
- `Cross-Origin-Opener-Policy: same-origin`;
- `Cross-Origin-Resource-Policy: same-origin`.

M3 revisits caching for file reads.

**Pages (owner decision 2026-12-21, issue #4: option 2 of 3):**
- They are server-rendered from compile-time askama templates
  (`templates/`), which escape every value by default, quotes included.
  No page builds HTML by hand.
- One embedded stylesheet, `GET /static/admin.css` (public, since the
  login page uses it); the CSP allows styles from this origin only. No
  inline styles, no external resources.
- The file browser (M4-1, `src/http/files.rs`) is described in
  `docs/namespace-and-mirrors.md` section 4.
- No scripts; the CSP names no script source. The options not chosen:
  hand-written HTML without styles (as in M2), and templates plus a small
  embedded script.
- A new device's app password appears once, on the creation response. It is
  never shown again and is never put in a URL.

**Errors:**
- Internal errors are logged to stderr as `error: <context>: <error>`. They
  carry no request headers, cookies, or bodies, and the clients get
  `internal error`.
- Handshake failures are not logged per connection.
- Section 9 lists every place that writes output.

## 8. Login rate limits (`limit.rs`, M2-3)

**Buckets:** every login POST takes one token from its source's bucket and
one from the global bucket. This happens after the Origin check and before
the password is hashed.

| Bucket | Burst | Then | Per hour |
|---|---|---|---|
| Per source | 10 | one per 30 s | 120 |
| Global (all non-loopback sources) | 30 | one per 6 s | 600 |

**Refused attempts:**
- They get 429 with `Retry-After` in whole seconds, rounded up, and the login
  form with "Too many sign-in attempts".
- No password is checked, no session is created or ended, and the answer is
  the same for every username.
- A refusal charges neither bucket.

**What counts:**
- A failed login keeps its charge. So does a dropped request or an internal
  error.
- A successful login gives both tokens back, and so does a hasher that
  refused the work (`Busy`, 503), so neither costs the owner anything.

**Sources:**
- The source is the peer address of the TCP connection. The server inserts it
  into each request as `ClientAddr`; forwarded headers are never read.
- IPv4 counts per address, also when mapped into IPv6.
- IPv6 counts per /64, which one client usually controls whole.
- A request without an address (only in-process tests) is one shared,
  non-loopback source.

**No permanent lockout:**
- Buckets refill continuously, so an attack delays logins only while it
  lasts, and each source's own bucket refills independently of others.
- Loopback sources skip the global bucket but keep their own. While a
  distributed attack drains the global bucket, the operator can still sign in
  on the machine itself or through an SSH tunnel.
- If everything reaches the server over loopback, as with an unsupported local
  proxy, the loopback bucket limits all of it together.

**Bounded state:**
- At most 4096 source buckets are kept.
- A bucket that has refilled is the same as none, so those are dropped first.
  If all are in use, the bucket closest to full is dropped.
- Dropping a bucket returns at most one burst to that source; the global
  bucket still holds.
- The state is a `Mutex` held only for arithmetic, never across an await.
  Time comes from the monotonic clock, so a wall-clock jump cannot refill a
  bucket.

**Not limited:**
- DAV Basic authentication. An app password carries 256 random bits, so it
  cannot be guessed online. Checking it costs one lookup and an HMAC, not
  Argon2, and the owner password is never accepted over Basic. Request
  floods are bounded by the connection limit (section 2).
- Owner routes with a cookie: a session token is likewise 256 random bits.

## 9. Logs (M2-3)

The service's only log is its stdout and stderr.

| Source | Writes |
|---|---|
| `serve` | certificate source and path, certificate fingerprint, listen address, `stopped`, and a top-level error |
| `internal_error` (`http/mod.rs`) | `error: <fixed context>: <error>`: an `AuthError`, fixed text, or since M3 a namespace or pool error, which can name a path |
| accept loop (`http/server.rs`) | `error: accepting a connection: <OS error>` |
| CLI commands | as in ADR 0008 and 0009; `init-keys` shows the recovery key once, on purpose |

- `AuthError` messages hold static text, ids, and SQLite or Argon2 error
  texts, none of which quote inputs.
- Secret types have redacting `Debug` output (ADR 0009).
- A closed output pipe never stops the server: its lines are then lost.
- Requests, refusals, and authentication failures are not logged at all.

**Checks:**
- `tests/log_sites.rs` lists every print site in library code. A new one fails
  the test until it is reviewed and added.
- `the_server_log_contains_no_secrets` runs the real binary through: wrong and
  right logins; device creation; DAV with good, forged, malformed, and
  owner-password Basic credentials; ambiguous credentials; a stale cookie; the
  rate limit; logout; SIGTERM; and `reset-password`.
- Normal operation writes nothing to stderr. None of eleven secrets appears in
  the output: passwords, the session token and CSRF token, the app password,
  its secret part, and the Basic header encodings.

## 10. Not done, and open points

| Item | Where |
|---|---|
| WebDAV methods | M3 |
| Owner password change and full UI | M4 |
| `/healthz` (off by default) | Not routed |

- **Windows:** the aws-lc-sys build, signal handling, and key-file
  permissions are untested there.
- **Clients:** no browser or rclone run has been made; tests use rustls and
  hyper clients.
- **Rate limits:** the values are judgement, not measurement. Remembering
  sources that once logged in successfully, so they could also skip the
  global bucket, would add lockout resistance but is not done. Limit state
  is in memory, so a restart refills every bucket.
