# ADR 0009 - Owner login, sessions, device credentials, and the commit fence

Status: **implemented as M2-1 (2026-12-08): the library and CLI, with no
network service yet.** These are implementation decisions within
`docs/access-and-mounting.md` sections 1-4 and ADR 0001 section 5 (restore
must not revive credentials). Owner decisions:
- sessions last 7 days idle and 30 days at most;
- TLS (M2-2) uses the owner's PEM files when given, otherwise a generated
  self-signed certificate.

## 1. Credential families (`src/auth/`, migration 0006)

They are kept separate:

| Family | Secret | Stored | Used for |
|---|---|---|---|
| Owner password | Human-chosen, 12-256 characters after NFKC, no control characters | Argon2id PHC string | Browser login only |
| Browser session | 32 random bytes, a 64-hex cookie value | SHA-256 of the token | `/admin`, `/api`, browser DAV (M2-2) |
| Device app password | `cpd-<id>-<64 hex>`: public id plus 32 random bytes | HMAC-SHA256 keyed by the secret over a context and the id | Mounts (HTTP Basic with the owner username) |

- Provider credentials (M8) and the data key (ADR 0008) are separate again.
- The owner password is never a mount credential, and an app password is
  never an owner password.
- Secrets are zeroized on drop. Their `Debug` output is redacted.

## 2. Owner

- One row only. It is created and reset by local CLI commands
  (`init-owner`, `reset-password`); there is no network setup endpoint and
  no default password.
- Passwords are read from the terminal without echo (rpassword), or as two
  lines of stdin when stdin is not a terminal. They are never taken as
  arguments.
- Usernames are NFC, 1-64 characters, with no `:` (HTTP Basic), no control
  characters, and no surrounding whitespace.
- **Hashing:**
  - Argon2id v1.3 with m = 19 MiB, t = 2, p = 1, and a 16-byte random salt
    (argon2 0.6.0).
  - At most `concurrent_hashes` (default 2) run at once, on blocking
    threads. Further requests are refused at once as `Busy`, not queued, so
    hashing memory is at most 2 × 19 MiB.
  - The parameters of a stored hash are checked before use (m ≤ 256 MiB,
    t ≤ 16, p ≤ 8, Argon2id only).
- **Login:**
  - A wrong username is checked against a decoy hash, so it costs the same
    as a wrong password.
  - Every failure is the same `InvalidCredentials`.
  - Rate limits: per source and globally, done in M2-3 (ADR 0010
    section 8).
- **Password reset** revokes every session and device in the same
  transaction (reason `password-reset`). The owner logs in again and
  re-enrolls devices.

## 3. Sessions

- **Login** creates a new session: a session id is never reused or carried
  over, and no session exists before login.
- **Validity:** not revoked, `now < absolute_expiry`, and
  `now < last_seen + idle`.
- **Last use** is written at most once per `touch_interval` (60 s), so
  reads do not become writes.
- **Limit:** at most `max_sessions` (32) are active; at login the least
  recently used beyond the limit are revoked (reason `limit`).
- **Pruning:** rows revoked, absolutely expired, or idle for a further idle
  period are deleted at login, so the table stays bounded.
- **Ending sessions:** logout, revoking one session, and revoking all but
  the caller's own.
- **CSRF token:** HMAC-SHA256 keyed by the session token over a fixed
  context, compared in constant time.
  - It is derived, not stored, so it is valid exactly while its session is.
  - The HTTP layer (M2-2) requires it for every cookie-authenticated
    mutation.

## 4. Device credentials

- **Fields:** label (1-64 characters), capability (`read-only` or
  `read-write`), optional expiry, last use (throttled like sessions), and a
  revocation time and reason.
- **Limit:** at most `max_devices` (256) are active.
- **Ids:** they are part of app passwords and are never reused (rows are
  never deleted; trigger).
- **Authentication:**
  - Parse the app password, look up the id, and check the verifier in
    constant time, then the owner username.
  - Every failure is `InvalidCredentials`.
  - Device checks are cheap (one HMAC), so they need no hashing bound.
- **No administration:** a device grant never reports `can_administer`.
  Only owner sessions administer hosts, accounts, policies, devices, and
  backups.

## 5. Grants and the commit fence

- **`Grant`:** produced only by `Auth`. It holds the principal (owner
  session or device), the capability, and the clock.
- **`WriteFence` (in `metadata`):** a check run on the commit transaction's
  own connection. Storage therefore does not depend on `auth`
  (architecture section 3).
- **`Pool::commit_fenced`:** runs the fence first. A read-only grant is
  refused, and so is a credential that is revoked or expired at that
  moment.
  - SQLite has one writer, so a revocation committed before the commit is
    seen, and one committed after is ordered after it.
  - A long upload authenticated earlier therefore cannot publish after its
    credential was revoked; the previous version stays current.
- **Not yet fenced:** namespace mutations (mkdir, move, delete) get the
  same fence when DAV and admin handlers call them (M3/M4).

## 6. Restore

- The trigger `restores_revoke_credentials` revokes every session and
  device (reason `restore`) in the transaction that inserts the `restores`
  row (ADR 0008).
- A restored database therefore never revives a credential, whatever its
  checkpoint contained. The owner row is restored, so the owner logs in
  with the password valid at the checkpoint and re-enrolls devices.

## 7. Database invariants (migration 0006)

- Revocation is final.
- A session's token hash, creation, and absolute expiry are immutable.
- A device's capability, verifier, creation, and expiry are immutable.
- Devices and the owner are never deleted.
- Revocation reasons are an enumerated set.

## 8. Open points

- **M2-2 (done, ADR 0010):** HTTP/TLS, default-deny routing, Basic/cookie
  extraction, Origin and CSRF checks, security headers, and 401 rather than
  redirects for DAV.
- **M2-3 (done, ADR 0010 sections 8-9):** login rate limits per source and
  globally without permanent lockout, the secret-free log check, and the M2
  gate.
- **Owner password change** while logged in (M4 settings) is not yet
  provided. Reset is the local operator path.
- **Timing:** a decoy hash equalizes wrong-username timing, but
  wall-clock timing is not measured in tests.
- **Windows:** the no-echo prompt and file permissions are untested there.
