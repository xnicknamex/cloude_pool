# ADR 0008 - Data-key storage, metadata backups, and restore

Status: **implemented as M1b-5 (2026-12-08).** These are implementation
decisions within ADR 0001 section 5 (recoverable envelope, checkpoints,
restore without working state) and ADR 0004 (format). Owner decisions:
the data key lives in a key file in the state directory; backups go to none,
a local directory, chosen accounts, or both, as configured (the admin
settings page is M4; there is a library API now).

## 1. Keys (`src/keys.rs`, migration 0005)

- **Data key:** 32 random bytes, used as the ADR 0004 master key for every
  content version and checkpoint. Key id 1 is the first and so far only key;
  rotation is not implemented.
- **Key file `data.key`:** in the state directory, outside Git with the rest
  of the state.
  - Layout: magic `CLPKEYF1`, pool id, key id, key, SHA-256 checksum.
  - Written through a temporary file with mode 0600 (Unix), fsync, rename,
    and a directory fsync.
  - On Unix, a file readable or writable by group or others is refused.
    Windows ACLs are not checked yet (Windows is unverified, as for the
    whole project).
- **Recovery key:** 256 random bits, shown once and stored nowhere.
  - Text form: Crockford base32 of the 32 bytes plus a 2-byte SHA-256
    checksum, 55 characters in groups of five. Parsing ignores case,
    hyphens, and spaces, maps I/L to 1 and O to 0, and rejects typos by the
    checksum.
  - No password stretching is needed: the key has full entropy.
- **Envelope:** the data key wrapped with AES-256-GCM.
  - KEK = HKDF-SHA256(salt = pool id, ikm = recovery key,
    info = "cloude_pool recovery kek v1" ‖ key id).
  - The AAD binds magic, pool id, and key id.
  - It also carries `key_check` = HKDF(pool id, data key,
    "cloude_pool key check v1" ‖ key id), which matches a key file to its
    keyring entry without the recovery key.
  - The envelope is 120 bytes. It is stored in the `keyring` table
    (immutable, never deleted) and next to every backup copy.
- **Operations (`Keyring`):**
  - `initialize`: creates the key, keyring row, and key file once.
  - `load`: reads the key file and checks pool, key id, and `key_check`.
  - `recover_keyfile`: rewrites a lost key file from the envelope and the
    recovery key.
- **Owner password and login reset** (M2) stay separate from the data key.

## 2. Backup settings and checkpoints (`src/backup/`)

- **Settings (`backup_settings`, `backup_accounts`):**
  - an optional local directory: absolute, existing, UTF-8, stored
    canonical, and not overlapping the state directory or any localdisk
    account root;
  - a set of existing, not removed accounts;
  - `keep_last`, 1 to 1000 (default 7).
  - With no directory and no account, backups are off: `backup_now` reports
    `NotConfigured`.
- **Checkpoint record:** `backup_now` first inserts a `writing` checkpoint
  row, so the snapshot names itself.
  - Its seq is above every earlier checkpoint and above the highest seq
    seen at any source during a restore.
  - The row holds the key id and a fresh 32-byte salt.
- **Snapshot:** `VACUUM INTO` a staging file under `backup-staging/`. It is
  a consistent SQLite snapshot, read from a reader connection, so the
  writer is not blocked.
- **Encryption:**
  - The snapshot is encoded with format v1, profile 1+2, as version
    2^63 + seq: authenticated 64 KiB frames bound to pool, version, key id,
    and salt.
  - Only data shard 0 of each stripe is kept. Each kept shard is one *part*
    object; parity is not stored, because each destination holds a full
    copy.
  - `frames_per_part` defaults to 256 (16 MiB parts).
- **Copies:**
  - The stripe count and one `planned` copy row per destination are
    recorded in one transaction before any upload, so every object a copy
    may have created can be named later.
  - For each destination, the envelope is written first as
    `cpe-<pool>-k<key id>`. If it already exists, it must be byte-identical.
  - Parts are named `cpb-<pool>-c<seq>-<salt prefix>-s<stripe>`. They are
    encoded one at a time and uploaded to all live destinations in parallel
    (at most 8).
  - A destination that fails is dropped for the rest of this checkpoint and
    reported.
  - The checkpoint is `complete` if at least one copy is `stored` in full,
    otherwise `failed`.
- **Recovery and cleanup:**
  - At `Backups::open` (once per store), staging is cleared and `writing`
    checkpoints, from a crash or a dropped future, become `failed`.
  - A backup that fails on this side (snapshot, staging, metadata) marks
    its checkpoint `failed` and cleans up at once, before it returns the
    error (2026-12-21); the next open repeats what that could not do.
  - Every copy of a failed or retired checkpoint that is not `absent` has
    its named parts deleted. Unreachable destinations stay counted as
    `remaining` and are retried at the next open or backup.
  - Only names derived from the pool's own rows are deleted.
- **Retention:** after each backup, complete checkpoints beyond `keep_last`
  (newest first) become `retired` and are cleaned up the same way.
  Envelopes are never deleted.

## 3. Restore (`backup::restore`, `cloude_pool restore`)

Input: a locked, empty state directory, the recovery key, and one or more
sources. A source is a backup directory or a localdisk account root, opened
read-only in effect: nothing is written or deleted there. No working
database or key file is needed, and no credential from inside the backup is
needed to reach the sources.

1. **Empty state required.** If the metadata file, `-wal`, or `-shm` exists,
   restore refuses with `StateNotEmpty`.
2. **Open envelopes.** List `cpe-` at every source (paginated) and open each
   envelope with the recovery key.
   - No envelope at all: `NoBackupFound`.
   - Envelopes were read but none opens: `WrongRecoveryKey`.
   - Envelopes exist but none could be read (2026-12-21):
     `EnvelopesUnreadable`, naming the sources and the reasons. The
     recovery key was not tried, so it may be right.
   - A source that cannot be listed is reported once in
     `unreadable_sources`.
   - Envelopes of two pools open: `AmbiguousPool`.
3. **Collect parts.** List the pool's `cpb-` parts at every source and group
   them by (seq, salt prefix, stripe), so copies of one part at different
   sources are alternatives.
4. **Decode, newest checkpoint first.**
   - Part 0's header must carry this pool, version 2^63 + seq, profile 1+2,
     the salt prefix, and a recovered key id.
   - Each part is fully verified (header, frames, trailer MAC) before its
     plaintext is written at its stripe offset of `restore.partial`. A
     damaged or missing copy is replaced by a copy from another source.
   - The decoded file must pass `PRAGMA integrity_check`, hold this pool id,
     and have an active keyring entry whose `key_check` matches the
     recovered key.
   - A checkpoint that fails any step is skipped and reported, and the next
     older one is tried. If none is usable: `NoUsableCheckpoint`.
5. **Install.** Rename to the metadata path, fsync the directory, write the
   key file from the recovered key, and open the store (migrations apply to
   older snapshots).
6. **Record.**
   - A `restores` row stores the time, the checkpoint, and the highest seq
     seen, so new checkpoints never reuse a seq.
   - The restored checkpoint, still `writing` inside its own snapshot, is
     marked `complete`. Its copies were recorded after the snapshot, so
     the destinations configured in the snapshot are recorded for it as
     `planned` (may exist; 2026-12-21). Retention then deletes its parts
     there once it is retired. A destination changed in the moment
     between reading the settings and taking the snapshot is missed.
   - M2 binds sessions and device credentials to the latest restore, so a
     restored database never revives credentials (ADR 0001).

CLI:
- `cloude_pool init-keys --state-dir D` prints the recovery key on stdout
  once. The warning goes to stderr.
- `cloude_pool restore --state-dir D --from DIR [--from DIR]...` reads the
  recovery key from stdin. A source that is not an existing directory is
  refused, not created.

## 3a. Backup page and schedule (M4-4, issue #8, 2026-12-21)

- `serve` opens the backup service beside the pool once a data key
  exists, with the same opened accounts.
- `/admin/backups` (`src/http/backups.rs`) changes every setting at once
  (`Backups::set_settings`: all checked before any changes): local
  folder, accounts, checkpoints to keep, schedule. It shows the recovery
  point (newest complete checkpoint and its age; a problem when there is
  none or it is older than two scheduled intervals), the newest
  checkpoints with each copy's state, and the newest runs with what
  failed and why.
- Migration 0009 adds `backup_settings.schedule_minutes` (15 to 10080,
  default daily, NULL for none) and `backup_runs`, the record of each
  manual or scheduled run (outcome complete, partial, or failed, and one
  line per failed destination; the newest 100 are kept). A checkpoint
  itself never reads the schedule.
- One daemon task runs every backup (`BackupHandle`): a requested run
  ("back up now" asks; the request returns at once), else a scheduled
  one when a schedule and a destination are set and the last run started
  a whole interval ago. It looks every minute and prints each run.
  Stopping the server stops it; an interrupted checkpoint is marked
  failed and cleaned up by the next `Backups::open`.
- Restore stays the offline CLI operation of section 3.

## 4. Consequences and open points

- **Recovery point is the last checkpoint.** Nothing schedules backups yet;
  the daemon/admin (M4) will.
  - Namespace changes after the checkpoint are lost.
  - Files deleted or overwritten after it may restore as entries whose
    objects were already deleted. Reads then fail as unavailable; the
    restore does not invent data.
  - Objects of versions written after the checkpoint are orphans in
    accounts. Their names cannot collide with new ones, because names
    carry a fresh salt.
  - Reconciling such entries and sweeping orphans by owned-name prefix
    belongs to the failure/reconciliation work (M5/M6). It is not
    automatic, so a stale backup cannot undo a deletion silently. (Exists
    since M6-6, after the owner's approval; ADR 0014 section 7.)
- **Unknown checkpoints:** the restored database does not know checkpoints
  newer than the one it restored (for example a damaged newest one). Their
  parts stay at the destinations until a prefix sweep exists. Seq numbering
  above `highest_seen` keeps names distinct.
- **Partial copies of complete checkpoints:** a destination that failed
  during an otherwise complete checkpoint keeps its `planned` copy row.
  Its parts are deleted when that checkpoint retires.
- **No parity in backups:** every destination holds a full copy. Damage is
  repaired by another source's copy of the same part, not by erasure
  coding. One destination alone protects against loss of the working state
  only.
- **Restore validation is layered:** frame authentication rejects any
  modified byte before plaintext is used. The SQLite integrity check, pool
  id, and `key_check` guard against a wrong but authentic snapshot.
  Mutation testing cannot remove the authentication layer and still reach
  the later checks.
- **Interrupted restore:** before the rename, a retry starts over (the
  partial files are replaced). After the rename, the state directory is no
  longer empty and a retry is refused: clear the state directory and restore
  again. There is no CLI for `recover_keyfile` yet.
- **Key file write during initialization:** the key file is written inside
  the keyring transaction, so a keyring row never exists without its file.
  This is short local I/O while holding the write transaction. This pool's
  own file left without a row is overwritten by the next `initialize`. A
  damaged file or one of another pool is refused and kept, by `initialize`
  and by `restore`: it may be the last copy of a key (2026-12-17).
- **Showing the recovery key:** `init-keys` prints it just before the
  commit. If that fails, no keys exist and the command can be repeated. If
  the commit itself fails after printing, the command reports an error and
  the printed key is worthless.
- **File modes (Unix):** the metadata database is 0600, also when an earlier
  version created it, and the staging directories are 0700. Windows ACLs are
  not set.
- **Not done:**
  - key rotation;
  - scheduled backups;
  - the admin settings page (M4);
  - an envelope for a second recovery key;
  - Windows key-file ACLs;
  - removing an account that is a backup destination (no account removal
    exists yet; `set_accounts` refuses removed accounts).

**Hoster plugins ([ADR 0012](0012-hoster-plugins.md) section 17, proposed).**
The checkpoint format and the restore procedure do not change.
- **Restoring without a plugin.** Checkpoints already carry each
  account's backend id. A restore into a binary that lacks a referenced
  plugin succeeds, and those accounts are unavailable with a reason.
- **Restore sources.** Restoring from a provider-backed destination (M8)
  opens it through the plugin factory, without the metadata database.
  The location and credentials come from the operator at restore time,
  never only from inside the backup.
- **Pre-0008 checkpoints** restore through the normal migration path. The
  0008 table rebuild is tested on a restored pre-0008 snapshot
  (M4-0b-1, `tests/http_tls.rs`).
- **Deployment recovery** needs the deployment project, its `Cargo.lock`,
  and archived plugin sources, kept outside the pool like the recovery
  key.
