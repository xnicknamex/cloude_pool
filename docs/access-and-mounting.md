# Authentication, access, and mounting

Status: mostly planned behavior. Implemented so far: the auth core (M2-1, ADR
0009), the HTTPS service with its authentication boundaries (M2-2, ADR 0010),
and login rate limits plus the secret-free log check (M2-3, ADR 0010 sections
8-9). There is no cleartext mode at all, which is stricter than section 4
allows. WebDAV and mounts are not implemented. Owner requirements
are one user, restricted access, and authenticated mounting. The mechanisms below
are recommended defaults. Implement and test them locally in M2-M3 before any
real provider work. Primary references are listed in [sources](sources.md).

## Contents

1. Identity and route boundaries
2. Owner login and browser sessions
3. Per-device mount credentials
4. TLS, secrets, and recovery
5. Namespace and DAV behavior
6. Mount configuration and durability
7. Acceptance matrix

## 1. Identity and route boundaries

Use one owner identity, not multi-user registration or a tenant/ACL platform.
The owner can have multiple logged-in browser sessions and named mount devices.
Three credential families are distinct: owner login/session, mount credentials,
and cloud-provider account credentials. Data encryption keys are separate again.
Provider credentials belong to accounts of build-time hoster plugins
([ADR 0012](decisions/0012-hoster-plugins.md)). They are stored encrypted in the
metadata database under a key derived from the data key (decision D3). The
plugin gets a handle for its own account only. A plugin receives only its own account's configuration. This is a
dependency boundary, not process isolation.

| Surface | Required identity | Allowed actions |
|---|---|---|
| Login page and static login assets | Public, no pool metadata | Render login; submit rate-limited credentials |
| `/admin/` and `/api/` | Owner browser session | Directory display, placement/status, mirror/host/account/device management |
| `/dav/` with device Basic auth | Valid unrevoked device credential | File operations permitted by read-only/read-write capability |
| `/dav/` with browser cookie | Owner session; CSRF for unsafe methods | Browser file operations through the same file API |
| `/healthz` | Public only if enabled | Minimal alive/not-alive, no topology, paths, or account details |
| Detailed health/metrics | Owner session or private operator-only endpoint | No anonymous infrastructure inventory |

Default-deny routing. Authenticate before querying whether a path exists or
emitting filenames, ETags, ranges, account identifiers, or directory contents.
Protect OPTIONS/PROPFIND as well as GET/PUT. Do not rely on hiding UI buttons.
Reject ambiguous conflicting authentication schemes rather than escalating.
A mount credential never creates devices, edits mirror policy, or manages accounts.

## 2. Owner login and browser sessions

Bootstrap the owner through a local CLI/console workflow with no default password
and no unauthenticated network setup endpoint. Obtain passwords interactively,
not via command-line arguments logged by process listings or shell history.
Store the human password using Argon2id with a unique salt and reviewed work
parameters; benchmark login cost and bound simultaneous expensive verifications.

After login, rotate the session ID and store an opaque random session server-side.
Use a Secure, HttpOnly cookie with an appropriate SameSite policy; proposed
initial policy is Lax with explicit CSRF protection. No session token in URLs
or localStorage. Enforce idle and absolute expiry, logout invalidation, and owner
password-reset revocation. Keep failed responses generic and rate-limit per
source and owner without allowing an easy permanent account-lockout attack.

All cookie-authenticated mutations, including DAV mutations used by the browser,
require a CSRF token and approved Origin checks. Disable permissive CORS. GET
must not perform management changes. For device-authenticated unsafe methods,
reject an untrusted Origin when present; normal nonbrowser DAV clients need no
browser session or form token. Escape filenames, paths, account labels, and
provider error text in the UI; do not render untrusted HTML previews by default.

Browser file downloads should use attachment/content-type controls so uploaded
HTML cannot execute in the admin origin. Apply restrictive CSP and avoid exposing
raw storage/provider response bodies. Security headers do not replace escaping.

## 3. Per-device mount credentials

Create a separate named app password for each mount device after owner login.
Generate at least 32 cryptographically random secret bytes, include a non-secret
credential ID for lookup, display the full secret once, and store only a verifier.
A high-entropy secret can use a reviewed hash/HMAC verifier with constant-time
comparison; do not treat a human password as a high-entropy token. Keep any
verifier protection key separate from encrypted data keys.

Store device ID, owner ID, label, capability (`read-only` or `read-write`), creation,
optional expiration, revocation, and sanitized last-use metadata. Start with
whole-pool scope; per-path ACLs and multiple users are not part of this request.
Device credentials have no admin capability even if their owner is the admin.

Send owner username + device app password using HTTP Basic over HTTPS for broad
DAV client compatibility. Basic is encoding, not encryption. Do not accept the
owner's browser password as a mount password. Missing/invalid/revoked credentials
produce 401 with a Basic challenge, not a redirect to an HTML login page; an
insufficient capability produces 403. Read-only permits authenticated discovery,
listing and reads, but no PUT/DELETE/MKCOL/MOVE/COPY/PROPPATCH/LOCK/UNLOCK mutations.

Check credential status on every new request. Revocation must also fence pending
writes at the final commit transaction: if revocation commits first, the write
must not become visible afterward. Cancel tracked active streams best-effort.
Revocation cannot retract bytes already downloaded or plaintext in client caches.
Browser logout need not revoke unrelated mounts; the admin offers explicit
per-device and revoke-all actions. Password reset and disaster recovery should
revoke sessions and devices by default, with a documented re-enrollment flow.

## 4. TLS, secrets, and recovery

Use HTTPS for LAN/public access and validate certificates on clients. Bind to
loopback by default. Allow cleartext only under an explicit loopback development
mode, never by silently falling back after a certificate error. Do not document
`--no-check-certificate` as normal setup. A TLS-terminating reverse proxy is
acceptable only with a protected backend connection and a fixed trusted-proxy
configuration; arbitrary forwarded headers cannot bypass transport/security checks.

Keep credential stores, state DBs, recovery keys, and local cache outside Git.
Use restrictive OS permissions/ACLs. Do not log Authorization, cookies, app
passwords, OAuth responses, signed provider URLs, or key material. Redact before
constructing error objects; truncating a message is not sanitization.

A forgotten owner password must not make encrypted files mathematically
unrecoverable. Use a separate master-key recovery envelope and documented local
operator reset. Data key recovery and login reset are different operations.
Restoring an old database must not reactivate previously revoked credentials:
restore into a fresh authentication epoch and invalidate sessions/devices unless
a tested external revocation mechanism establishes equivalent safety.

## 5. Namespace and DAV behavior

Persist directories as collections with stable inode IDs, including empty ones.
Mounts and the browser call the same namespace and storage services. Plan support
for GET/HEAD/Range, PUT, MKCOL, PROPFIND, MOVE, COPY, DELETE, and the properties and
LOCK/UNLOCK behavior claimed to clients. Do not advertise a DAV compliance class
without its required semantics and tests. Authenticate before dispatching methods.

Validate both source and Destination of MOVE/COPY, including normalization and
allowed origin/prefix. Prevent traversal, cycles, root deletion, collisions and
ambiguous encoded separators. Define UTF-8 normalization, case sensitivity,
reserved names, timestamps, and length limits explicitly in M1/M3. Select and
test a portable naming profile for the supported Windows/Linux clients; reject
unsupported names consistently rather than renaming them silently.

Use ETags/version preconditions and lock checks to prevent two owner devices
from silently clobbering changes. In-flight reads pin a committed version. A new
PUT becomes visible atomically after its commit; a failed write preserves the old
version. Persist DAV locks if restart survival is claimed; otherwise specify and
test their invalidation. An in-memory lock system is not durable simply because
the HTTP server exposes LOCK. Browser mutations must honor relevant DAV locks.

For the Rust DAV adapter, use an explicit asynchronous upload-finalization and
commit boundary. Complete body/length/integrity validation before publication;
staging, flush, and finalization failures must not produce early success. Drop,
request cancellation, and task abort do not establish a commit or a rollback.
Use a reviewed narrow adapter/handler patch if the selected release cannot express
the storage contract. Do not acknowledge locally buffered but uncommitted content.

Carry the assessed dav-server risks into regression tests: no zero-filled output
on unexpected EOF, atomic destination replacement on MOVE, real shared locks,
and correct availability mapping. A streaming error after headers terminates
the response; it cannot retroactively replace the HTTP status. See DAV-1 through
DAV-5 in [Rust implementation](rust-implementation.md). These are acceptance gates
for the own handler the owner chose (ADR 0011), not statements that it exists.

Keep authoritative permissions and revocation in transactional metadata, not
mutable browser-session flags. Bound password verification and test concurrent
session requests and credential revocation at final commit.

Logical absence -> 404; temporary lack of k verified indexes -> 503 with retry
information where appropriate; authenticated permission failure -> 403;
placement/staging capacity exhausted -> 507; failed version/policy preconditions
-> a precise conflict/precondition error. Invalid ranges map to correct HTTP
range semantics, not the historical Python adapter's private EOF convention.
Directory listing can still show a committed unavailable file; never hide it
as though deleted or return a zero-filled/empty substitute.

## 6. Mount configuration and durability

Initial supported client target: rclone over WebDAV, with Linux FUSE and Windows
WinFsp. Native Windows WebDAV and davfs2 are optional later compatibility targets,
not implied support. Set up a WebDAV remote interactively with:

```text
name: cloudpool
type: webdav
url: https://YOUR-SERVER/dav/
vendor: other
user: OWNER-USERNAME
password: ONE-DEVICE-APP-PASSWORD
```

Status (M3-4, 2026-12-09): tested with rclone v1.76.0 on Linux, and on
Windows 11 with WinFsp against the server in WSL2, with local test accounts
over loopback (ADR 0011 section 4). Since M7-6 also on Windows against a server
running on Windows (`tests/mount_upkeep.rs`). `cloude_pool add-local-account`
adds local folders as simulated accounts for trying it. A new host stores
nothing, and uploads are refused with 507, until the owner confirms the
mirroring offer on its page under `/admin/hosts` (M5-4).
Protect the rclone config with restrictive permissions and its supported
config encryption where appropriate. Rclone password obscuring alone is not
secure config encryption. Do not put credentials into shared example
commands. Keep the config saved: rclone names its cache folder after the
remote's settings, and a config re-created for every mount hides the
previous mount's pending uploads.

The documented setup (owner decision, M3-4):

```bash
# Linux: create/use an empty mount directory; choose your protected cache path.
rclone mount cloudpool: /mnt/cloudpool --vfs-cache-mode full \
  --vfs-case-insensitive \
  --webdav-encoding "LtGt,DoubleQuote,Colon,Question,Asterisk,Pipe,BackSlash,Ctl,RightSpace,RightPeriod,InvalidUtf8,Dot"
# Windows PowerShell, after installing WinFsp; choose an unused drive letter.
# Windows mounts are case-insensitive already.
rclone mount cloudpool: X: --vfs-cache-mode full --webdav-encoding "<same list>"
```

Why these options, as tested in M3-4:
- `--vfs-cache-mode full`: editors' save patterns (temporary file and
  rename, backup copies) and random writes work. Close is acceptance into
  rclone's cache; the upload follows after the write-back delay.
- **Keep rclone's default `--vfs-write-back` (5 s).** With 0 s, a rename
  right after saving a small file was lost by rclone: the new content stayed
  on the server under the temporary name.
- `--vfs-case-insensitive`: the server's names are case-insensitive. Without
  this option a Linux mount lets `Readme.md` and `README.md` coexist
  locally; the server refuses the second (409), and it stays pending in the
  client.
- `--webdav-encoding`: the server refuses `? * : " < > | \` and a trailing
  dot or space in names. With the encoding they are stored as full-width
  look-alikes and shown as typed; without it such files stay pending
  forever. Windows device names (`CON`, `NUL`, ...) cannot be encoded and
  are always refused.
- Server limits a client meets (M3-5, ADR 0011 section 5):
  - an idle connection is closed after 30 s, and rclone reconnects
    (tested);
  - an upload that stops sending for 60 s gets 408 and keeps the old
    version;
  - a download the client stops reading for 120 s is cut off;
  - a GET that waits 30 s for a free download slot gets 503 with
    `Retry-After`.

  rclone's own idle limit (`--timeout`, 5 min) is longer.
- `--dir-cache-time` (default 5 min) is how long a mount takes to see other
  clients' changes. While the server is unreachable, files can be written
  only in directories whose listing is still cached; elsewhere creating a
  file fails at once with an I/O error.
- `--vfs-cache-mode off` (not recommended): close waits for the server's
  commit and reports a refused one as an I/O error, but editors' save
  patterns and random writes fail, and nothing is buffered offline.

On Windows (tested with WinFsp):
- Close never waits for the server, even with `--vfs-cache-mode off`:
  Windows cannot report an error at close. A commit the server refuses is
  not reported to the application, and a refused delete looks done until
  the file is listed again. Check rclone's log, or the server, for what was
  committed.
- A case-only rename (`README.md` to `Readme.md`) is refused by the mount
  as an existing name; rename through another name.
- Names typed with full-width look-alikes (`？`) are stored with a `‛`
  marker. Names a Linux client stored for `?`, `*` and the like show with
  Private Use Area characters (often drawn as boxes). They are distinct
  files; use plain names where both systems share folders.
- After a revocation the mount refuses even cached files, but their
  plaintext stays in rclone's cache folder.

rclone deletes the target after each failed or cancelled upload, to clean up
a partial file. The server never publishes partial uploads, so it refuses
that DELETE (409) for 30 s after the same device's failed upload of that path
while the previous version is unchanged (ADR 0011 section 4). A real delete
by that device in that window must be repeated.

Choose explicit cache size/free-space budgets and separate cache directories
per concurrently mounted instance. Cache quotas are not a hard bound on open
files. Client caches may contain plaintext; protect the local device and cache
permissions. Server-side revocation is not secure erasure of already cached data.

**Three separate completion points:** application writes to the mount's local
cache; the client eventually uploads a DAV request; the server commits that
version and acknowledges according to its mirror policy. Rclone's documented
write-back behavior means application close is not proof of server or cloud
commit. Do not promise POSIX fsync-equivalent remote durability without evidence.
The admin can show only received/staged/committed server versions, not local
client work it has never received. Document pending uploads, reconnection,
shutdown, and drain procedures; verify by an independent read/server version.

Changes made in admin or another mount may be subject to client directory caching.
Document refresh/cache expiry, and test eventual visibility; do not claim instant
cross-client invalidation unless implemented and measured. Test timestamps with
the chosen plain-DAV client; do not assume vendor-specific properties work.

## 7. Acceptance matrix

| Test | Required outcome |
|---|---|
| No credentials on every DAV method | No metadata/content leak; authentication challenge |
| Valid read-only device; attempted mutation | Denied server-side; unchanged tree/data |
| Device token on host/mirror/admin routes | Denied; no privilege escalation |
| Browser login/logout/expiry/CSRF | Correct session rotation and invalidation; unsafe cross-origin mutations rejected |
| Revoke device during staged upload | No later commit after revocation wins the transaction race |
| Read cached bytes after revocation | Documented client-local limitation, not claimed server failure |
| Nested and empty dirs via mount/admin | Same persistent namespace after restart |
| Atomic-save rename and concurrent overwrite | Lock/precondition policy enforced; previous version safe |
| Interrupted/length-mismatched PUT or failed finalization | No early success or publication; prior committed version preserved |
| Unexpected short read, corrupt shard, unavailable content | Fail/terminate safely; never substitute zero bytes |
| Overwrite MOVE interrupted during replacement | Atomic namespace result; old destination not lost on failure |
| Unsupported/encoded path names and Destination | No traversal or cross-root effects |
| Server failure after client close | Pending client write not falsely described as durable |
| HTTPS/certificate failure | No insecure fallback or token leakage |
| Restore old auth DB | Old sessions/devices stay invalid |
| Linux and Windows client runs | Separate recorded outcomes; no inferred platform pass |

M2 executed the authentication-boundary part of the rows for missing
credentials, device tokens on admin routes, browser login/logout/expiry/CSRF,
HTTPS failure, and an old restored auth DB, on Linux only (see
[verification](verification.md), M2-3). Those rows still need rerunning
against real DAV and admin handlers in M3/M4.

M3-3 and M3-4 executed, on Linux only:
- the DAV rows through the handler: missing credentials on every method,
  read-only devices, revocation at commit, interrupted and length-mismatched
  PUTs, short reads and unavailable content, overwrite-MOVE, and encoded
  paths and destinations;
- with real rclone v1.76.0 mounts: read-only devices, cached bytes after
  revocation, nested and empty directories across a restart, atomic save and
  concurrent overwrite, an interrupted PUT, and the server failing after a
  client's close.

The rclone client rows were also run on Windows 11 with WinFsp against the
server in WSL2, and in M7-6 against a server on Windows. The admin rows ran in
Chrome (M7-6), and M7-7 checks every route with every kind of credential.
