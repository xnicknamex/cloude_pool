# Running the server

For the owner who runs `cloude_pool` as a service. Mounting, TLS on clients, and the
limits of mounts are in `access-and-mounting.md`.

**Not for real data yet.** The only storage in this build is local folders that
stand in for cloud accounts.

**Supported systems.** Tested means that the full test suite passes there.

| | Tested | Not tested |
|---|---|---|
| Server | Linux x86_64 (Ubuntu), Windows 11 x86_64 | ARM, macOS, musl, network shares as state directory |
| Mounts | rclone 1.76.0 with FUSE (Linux) or WinFsp (Windows 11) | other WebDAV clients, such as Explorer or davfs2 |
| Browser | Chrome 158: every page and form | Firefox 162: only that it sends what sign-in needs; Safari |

## 1. Install

Archives for x86_64 Linux and Windows come from the "Package" workflow (kept with its
run for 30 days) or from `packaging/package.sh`. Each has a checksum beside it:

```bash
sha256sum -c cloude_pool-*.sha256
tar -xzf cloude_pool-*.tar.gz
sudo install -m 755 cloude_pool-*/cloude_pool /usr/local/bin/
```

On Windows compare `Get-FileHash cloude_pool-*.zip` with the `.sha256` file. The
checksum finds a damaged download; the archives are not signed, so it does not prove
who built them.

## 2. First setup

The state directory holds the metadata, the data key, and uploads on their way. Put it
on a local disk (not a network share) with about 170 MB free per upload that runs at
the same time, and let only the server's user read it.

```bash
cloude_pool init-owner --state-dir /var/lib/cloude_pool --username <NAME>
cloude_pool init-keys  --state-dir /var/lib/cloude_pool
```

`init-keys` shows the **recovery key once**. Write it down and keep it away from this
machine: without it no backup can be restored.

Then sign in at `https://127.0.0.1:8443/`, add hosts and accounts, confirm the offer
to mirror on each host's page, set up **Backups**, and create a credential per device.

## 3. As a service on Linux

`cloude_pool.service` in the archive runs the server as its own user:

```bash
sudo useradd --system --home-dir /var/lib/cloude_pool --shell /usr/sbin/nologin cloude_pool
sudo install -d -o cloude_pool -g cloude_pool -m 700 /var/lib/cloude_pool
sudo -u cloude_pool cloude_pool init-owner --state-dir /var/lib/cloude_pool --username <NAME>
sudo -u cloude_pool cloude_pool init-keys --state-dir /var/lib/cloude_pool
sudo cp cloude_pool.service /etc/systemd/system/
sudo systemctl enable --now cloude_pool
```

The unit may write only to the state directory. For accounts or backups in local
folders, add them with `sudo systemctl edit cloude_pool`:

```ini
[Service]
ReadWritePaths=/srv/pool /srv/backups
```

To listen on the network, change `--listen` the same way (first an empty `ExecStart=`,
then the full line) and name the certificate files, or `--tls-name` for the generated
one.

## 4. In the background on Windows

The server is a console program, not a Windows service. The Task Scheduler can run it
without a window: a task "At startup", "Run whether user is logged on or not", without
the time limit, with this action (it appends the log to a file):

```text
cmd /c ""C:\cloude_pool\cloude_pool.exe" serve --state-dir C:\cloude_pool\state >> C:\cloude_pool\server.log 2>&1"
```

Ending the task kills the process. That loses no committed file: the next start cleans
up what was under way. In a console, Ctrl-C stops it in order. **This setup has not
been tested**; the server itself is tested on Windows.

## 5. Watching it

- **`/healthz`** answers `ok` without a login while the server accepts requests. It says
  nothing about accounts:
  `curl --cacert /var/lib/cloude_pool/tls/self-signed.crt.pem https://127.0.0.1:8443/healthz`
- **Health and incidents** (`/admin/status`): what is out, since when, and what you can do.
- **Metrics** (`/admin/metrics`): requests, failures, files, jobs, and what each account
  stores.
- **The log** goes to standard output (`journalctl -u cloude_pool`), after a few start lines
  one event per line:

  ```text
  time=2026-12-23T12:43:38Z level=warn area=outage msg="disks / d0 since 2026-12-23 12:40 UTC: ..."
  ```

  `level` is `info`, `warn`, or `error`. Text is quoted and escaped. It names files,
  hosts, and accounts, but no passwords, tokens, or keys. Look for `area=outage` (an
  outage longer than the hours in the settings) and `level=error`.

## 6. Stop, update, go back

- **Stop:** `systemctl stop cloude_pool` lets open connections finish for up to 10
  seconds. Unfinished uploads fail and leave the previous version in place.
- **Other commands** (`reset-password`, `plugins`, ...) need the server stopped; the
  state directory is locked while it runs.
- **Update:** stop, copy the whole state directory somewhere safe, replace the program,
  start. The new version changes the database at its first start, and an older version
  then refuses it. To go back, put the copy back together with the old program;
  everything stored since is lost to it.

## 7. Restore

On a new machine or into an empty state directory, with the recovery key at hand:

```bash
cloude_pool restore --state-dir <EMPTY_DIR> --from <BACKUP_DIR>
cloude_pool serve --state-dir <EMPTY_DIR>
```

It asks for the recovery key. All sessions and device credentials end; create new ones.
Nothing is deleted from the accounts until you allow it under **Settings**, because the
backup may be older than what is stored. Files committed after the backup are not in it.

## 8. When something fails

Nothing in this table deletes or gives up data on its own.

| What you see | What it means | What to do |
|---|---|---|
| An account is `suspect`, `unavailable`, or `rate_limited` | It does not answer, or asks for a pause. Files stay readable from the other accounts and hosts. | Usually nothing: it is tried again at "Next try". |
| An account needs a login | Its credential expired or was refused. | Open the account's login page and sign in again. |
| An outage is marked "long" | It has lasted longer than the hours in the settings. | If the account will come back, wait. If it still answers but should go, **drain** it. Only if it is gone for good, preview **Declare lost**. |
| An account was declared lost and is back | Its objects are not used. | "The account is back" on its page. |
| "plugin ... is not in this build" or "is disabled" | This program lacks the plugin, or `--plugins` leaves it out. | Start a build that has it. Nothing on the account is lost. |
| A mirror job is `blocked` | Its reason is on the job page: often no free account or too little space. | Remove the cause. It is tried again on its own, or at once with "Retry". |
| A drain does not end | No other account of the host can take the objects. | Add an account to the host, or free space. |
| Uploads fail with 507 | No host is a mirror target, a host has too few usable accounts, or the accounts or the state directory's disk are full. | Confirm the host's mirroring offer, add accounts, or free space. |
| Uploads or reads fail with 503 | No host has enough accounts that answer. | Look at **Health and incidents**. The mount tries uploads again; do not empty its cache. |
| `/dav` answers 501 | There is no data key yet. | Stop the server and run `init-keys`. |
| A backup failed, or the recovery point is old | A destination was not reachable, or its disk is full. | See the reason under **Backups**, then "Back up now". |
| "state directory ... is in use" | Another server or command is running on it. | Stop that one first. |
| "the key file ... is missing" or "is damaged" | The data key on this machine is gone. | Restore into an empty state directory with the recovery key (section 7). Keep the old directory until that worked. |
| "the key file ... is readable by other users" | Its permissions are too open. | `chmod 600` on the file, then start again. |
| The database cannot be opened or is damaged | The metadata on this machine is gone. | Restore (section 7). Keep the old directory until that worked. |
| The owner's password is lost | | Stop the server and run `cloude_pool reset-password`. It ends all sessions and device credentials. |
| A device is lost or stolen | It can use `/dav` until it is revoked, but no page of the administration. | Revoke it on the overview page. What its cache holds stays on the device. |
| Someone knows the owner's password | They can do everything. | `reset-password`: it ends every session and device credential. Then read the audit log, and create new credentials. |
| The recovery key is lost | The running server is not affected, but its backups cannot be restored. | There is no command yet that makes a new one. Copy all files into a new pool while this one runs. |
