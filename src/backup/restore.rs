//! Restore into an empty state directory from backup sources, using only the
//! owner's recovery key: no working database or key file is needed.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, Connection, SqliteConnection};

use super::{
    BackupError, CHECKPOINT_VERSION_BASE, ENVELOPE_PREFIX, part_prefix, read_small, to_i64,
};
use crate::config::ReadConnections;
use crate::hosts::{
    Backend, BackendError, LocalDisk, LocalDiskConfig, MAX_LIST_LIMIT, ObjectName, StoredObject,
};
use crate::keys::{self, ENVELOPE_LEN, Envelope, KeyError, RecoveryKey};
use crate::metadata::{BEGIN_WRITE, MetadataStore, in_transaction};
use crate::state::StateLock;
use crate::storage::format::{
    DataKey, HEADER_LEN, KeyId, PoolId, Profile, ShardHeader, ShardIndex, VersionIdentity,
    VersionKeys, decode_stripe_range, hex, verify_shard_object,
};

/// What [`restore`] did.
#[derive(Debug)]
pub struct RestoreReport {
    /// The checkpoint installed.
    pub checkpoint: u64,
    /// The highest checkpoint seen at any source; new checkpoints number
    /// above it.
    pub highest_seen: u64,
    /// Newer checkpoints that could not be used, and why.
    pub skipped: Vec<(u64, String)>,
    /// Sources that could not be listed (by position), and why.
    pub unreadable_sources: Vec<(usize, String)>,
}

/// Opens an existing local backup directory (or localdisk account root) as
/// a restore source.
pub async fn open_local_backup_dir(dir: &Path) -> Result<Arc<dyn Backend>, BackupError> {
    let is_dir = tokio::fs::metadata(dir)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if !is_dir {
        return Err(BackupError::InvalidLocalDir {
            path: dir.to_path_buf(),
            reason: "not an existing directory",
        });
    }
    Ok(Arc::new(LocalDisk::open(LocalDiskConfig::new(dir)).await?))
}

async fn list_all(backend: &dyn Backend, prefix: &str) -> Result<Vec<StoredObject>, BackendError> {
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let page = backend
            .list(prefix, cursor.as_ref(), MAX_LIST_LIMIT)
            .await?;
        out.extend(page.objects);
        match page.next {
            Some(next) => cursor = Some(next),
            None => return Ok(out),
        }
    }
}

/// Copies of each part of one checkpoint: stripe -> (source, name, length).
type Parts = BTreeMap<u64, Vec<(usize, ObjectName, u64)>>;

/// Parses `c<seq>-<salt prefix>-s<stripe>` after the pool's part prefix.
fn parse_part(rest: &str) -> Option<(u64, String, u64)> {
    let mut fields = rest.split('-');
    let seq = fields.next()?.strip_prefix('c')?.parse().ok()?;
    let salt = fields.next()?;
    let stripe = fields.next()?.strip_prefix('s')?.parse().ok()?;
    (fields.next().is_none() && salt.len() == 8).then(|| (seq, salt.to_owned(), stripe))
}

/// Restores the newest usable checkpoint into the locked, empty state
/// directory, writes the key file, and opens the store.
///
/// Envelopes found at the sources are opened with `recovery`; the parts of
/// each checkpoint, newest first, are verified and decoded, possibly from
/// different sources, and the result must pass SQLite's integrity check and
/// match the pool and key. The restored database records the restore.
pub async fn restore(
    lock: StateLock,
    read_connections: ReadConnections,
    recovery: &RecoveryKey,
    sources: &[Arc<dyn Backend>],
) -> Result<(MetadataStore, RestoreReport), BackupError> {
    let metadata = lock.metadata_path().to_path_buf();
    let state_dir = lock.state_dir().to_path_buf();
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", metadata.display()));
        if tokio::fs::try_exists(&path)
            .await
            .map_err(BackupError::Staging)?
        {
            return Err(BackupError::StateNotEmpty(path));
        }
    }

    // 1. Data keys from the envelopes the recovery key opens.
    let mut unreadable_sources: Vec<(usize, String)> = Vec::new();
    // Envelopes that were read, and those that could not be.
    let mut read_envelope = false;
    let mut unreadable_envelopes: Vec<(usize, String)> = Vec::new();
    let mut pool: Option<PoolId> = None;
    let mut keys: BTreeMap<u32, DataKey> = BTreeMap::new();
    for (i, source) in sources.iter().enumerate() {
        let objects = match list_all(source.as_ref(), ENVELOPE_PREFIX).await {
            Ok(objects) => objects,
            Err(e) => {
                unreadable_sources.push((i, e.to_string()));
                continue;
            }
        };
        for object in objects {
            if object.len != ENVELOPE_LEN as u64 {
                continue;
            }
            let envelope = match read_small(source.as_ref(), &object.name, object.len).await {
                Ok(bytes) => Envelope::from_bytes(&bytes).map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let envelope = match envelope {
                Ok(envelope) => envelope,
                Err(reason) => {
                    unreadable_envelopes.push((i, format!("{}: {reason}", object.name.as_str())));
                    continue;
                }
            };
            read_envelope = true;
            if let Ok(key) = envelope.open(recovery) {
                if pool.is_some_and(|p| p != envelope.pool) {
                    return Err(BackupError::AmbiguousPool);
                }
                pool = Some(envelope.pool);
                keys.insert(envelope.key_id.get(), key);
            }
        }
    }
    let Some(pool) = pool else {
        // A wrong key is reported only if it was tried on an envelope.
        return Err(if read_envelope {
            KeyError::WrongRecoveryKey.into()
        } else if !unreadable_envelopes.is_empty() {
            BackupError::EnvelopesUnreadable(unreadable_envelopes)
        } else {
            BackupError::NoBackupFound
        });
    };

    let dir = state_dir.clone();
    tokio::task::spawn_blocking(move || keys::check_keyfile_replaceable(&dir, pool))
        .await
        .map_err(|e| BackupError::Worker(e.to_string()))??;

    // 2. Every part of every checkpoint of this pool, at any source.
    let prefix = part_prefix(pool);
    let mut checkpoints: BTreeMap<(u64, String), Parts> = BTreeMap::new();
    for (i, source) in sources.iter().enumerate() {
        let objects = match list_all(source.as_ref(), &prefix).await {
            Ok(objects) => objects,
            Err(e) => {
                // Once per source, if step 1 could not list it either.
                if !unreadable_sources.iter().any(|(j, _)| *j == i) {
                    unreadable_sources.push((i, e.to_string()));
                }
                continue;
            }
        };
        for object in objects {
            let Some(rest) = object.name.as_str().strip_prefix(&prefix) else {
                continue;
            };
            if let Some((seq, salt, stripe)) = parse_part(rest) {
                checkpoints
                    .entry((seq, salt))
                    .or_default()
                    .entry(stripe)
                    .or_default()
                    .push((i, object.name, object.len));
            }
        }
    }
    let highest_seen = checkpoints.keys().map(|(seq, _)| *seq).max().unwrap_or(0);

    // 3. Newest first, the first checkpoint that restores completely.
    let partial = state_dir.join("restore.partial");
    let part = state_dir.join("restore.part");
    let mut skipped = Vec::new();
    let mut restored = None;
    for ((seq, salt), parts) in checkpoints.iter().rev() {
        let attempt =
            decode_checkpoint(*seq, salt, parts, pool, &keys, sources, &partial, &part).await;
        let _ = tokio::fs::remove_file(&part).await;
        let attempt = match attempt? {
            Ok(identity) => validate(&partial, pool, &keys)
                .await?
                .map(|key_id| (identity, key_id)),
            Err(reason) => Err(reason),
        };
        match attempt {
            Ok(found) => {
                restored = Some((*seq, found));
                break;
            }
            Err(reason) => {
                skipped.push((*seq, reason));
                let _ = tokio::fs::remove_file(&partial).await;
            }
        }
    }
    let Some((seq, (identity, key_id))) = restored else {
        return Err(BackupError::NoUsableCheckpoint { skipped });
    };

    // 4. Install the database, then the key file, then record the restore.
    tokio::fs::rename(&partial, &metadata)
        .await
        .map_err(BackupError::Staging)?;
    let dir = state_dir.clone();
    let key = keys
        .get(&key_id.get())
        .cloned()
        .ok_or(KeyError::NotInitialized)?;
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        std::fs::File::open(&dir)
            .and_then(|d| d.sync_all())
            .map_err(KeyError::Io)?;
        keys::write_keyfile(&dir, pool, key_id, &key)
    })
    .await
    .map_err(|e| BackupError::Worker(e.to_string()))??;
    let store = MetadataStore::open(lock, read_connections).await?;
    let now = crate::clock::unix_now_ms().ok_or(BackupError::Clock)?;
    in_transaction(
        store.writer(),
        BEGIN_WRITE,
        async |conn: &mut SqliteConnection| {
            // Observations of another time, perhaps from another machine.
            sqlx::query("DELETE FROM account_health")
                .execute(&mut *conn)
                .await?;
            sqlx::query(
                "INSERT INTO restores (restored_at_ms, checkpoint_seq, highest_seen_seq) \
                 VALUES (?, ?, ?)",
            )
            .bind(now)
            .bind(to_i64(seq)?)
            .bind(to_i64(highest_seen)?)
            .execute(&mut *conn)
            .await?;
            // The snapshot recorded its own checkpoint as still being written.
            let completed = sqlx::query(
                "UPDATE checkpoints SET state = 'complete', plaintext_len = ?, \
                 stripe_count = ? WHERE seq = ? AND state = 'writing'",
            )
            .bind(to_i64(identity.plaintext_len())?)
            .bind(to_i64(identity.stripe_count())?)
            .bind(to_i64(seq)?)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            // Its copies were recorded after the snapshot. The destinations
            // configured in the snapshot are where it was written; recorded
            // as `planned` (may exist), so that retention deletes its parts
            // there once it is retired.
            if completed == 1 {
                sqlx::query(
                    "INSERT INTO checkpoint_copies (seq, account_id, local_dir, state) \
                     SELECT ?1, NULL, local_dir, 'planned' FROM backup_settings \
                     WHERE local_dir IS NOT NULL \
                     UNION ALL \
                     SELECT ?1, account_id, NULL, 'planned' FROM backup_accounts",
                )
                .bind(to_i64(seq)?)
                .execute(&mut *conn)
                .await?;
            }
            Ok::<_, BackupError>(())
        },
    )
    .await?;
    Ok((
        store,
        RestoreReport {
            checkpoint: seq,
            highest_seen,
            skipped,
            unreadable_sources,
        },
    ))
}

/// Decodes one checkpoint into `partial`. The outer error is local and
/// fatal; the inner one is why this checkpoint cannot be used.
#[allow(clippy::too_many_arguments)]
async fn decode_checkpoint(
    seq: u64,
    salt_prefix: &str,
    parts: &Parts,
    pool: PoolId,
    keys: &BTreeMap<u32, DataKey>,
    sources: &[Arc<dyn Backend>],
    partial: &Path,
    part: &Path,
) -> Result<Result<VersionIdentity, String>, BackupError> {
    let _ = tokio::fs::remove_file(partial).await;
    // The identity comes from the first part's header and must be ours.
    let mut identity = None;
    for (source, name, len) in parts.get(&0).map(Vec::as_slice).unwrap_or_default() {
        if !fetch(sources[*source].as_ref(), name, *len, part).await? {
            continue;
        }
        let header = read_header(part).await?;
        let Some(header) = header else { continue };
        let id = header.identity;
        let expected = id.pool_id() == pool
            && id.version_id() == CHECKPOINT_VERSION_BASE + seq
            && id.profile() == Profile::OneTwo
            && hex(&id.salt().as_bytes()[..4]) == salt_prefix
            && header.stripe == 0
            && header.index == ShardIndex::new(0)
            && keys.contains_key(&id.key_id().get());
        if expected {
            identity = Some(id);
            break;
        }
    }
    let Some(identity) = identity else {
        return Ok(Err("no part 0 with a matching header".into()));
    };
    let key = &keys[&identity.key_id().get()];
    let version_keys = Arc::new(VersionKeys::derive(key, &identity)?);
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(partial).await.map_err(BackupError::Staging)?;
    for stripe in 0..identity.stripe_count() {
        let mut done = false;
        for (source, name, len) in parts.get(&stripe).map(Vec::as_slice).unwrap_or_default() {
            if !fetch(sources[*source].as_ref(), name, *len, part).await? {
                continue;
            }
            if decode_part(Arc::clone(&version_keys), stripe, part, partial).await? {
                done = true;
                break;
            }
        }
        if !done {
            return Ok(Err(format!("part {stripe}: no intact copy")));
        }
    }
    Ok(Ok(identity))
}

/// Downloads one object to `path`; false if the source failed.
async fn fetch(
    backend: &dyn Backend,
    name: &ObjectName,
    len: u64,
    path: &Path,
) -> Result<bool, BackupError> {
    let _ = tokio::fs::remove_file(path).await;
    let mut file = tokio::fs::File::create_new(path)
        .await
        .map_err(BackupError::Staging)?;
    if backend.get(name, 0..len, &mut file).await.is_err() {
        return Ok(false);
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .map_err(BackupError::Staging)?;
    Ok(true)
}

async fn read_header(path: &Path) -> Result<Option<ShardHeader>, BackupError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut raw = [0u8; HEADER_LEN];
        let mut file = std::fs::File::open(&path).map_err(BackupError::Staging)?;
        if file.read_exact(&mut raw).is_err() {
            return Ok(None);
        }
        Ok(ShardHeader::parse(&raw).ok())
    })
    .await
    .map_err(|e| BackupError::Worker(e.to_string()))?
}

/// Verifies one part and appends its plaintext at the stripe's offset of
/// `partial`; false if the part is damaged.
async fn decode_part(
    keys: Arc<VersionKeys>,
    stripe: u64,
    part: &Path,
    partial: &Path,
) -> Result<bool, BackupError> {
    let (part, partial) = (part.to_path_buf(), partial.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let range = keys.identity().stripe_plaintext_range(stripe)?;
        let mut source = std::fs::File::open(&part).map_err(BackupError::Staging)?;
        if verify_shard_object(&keys, stripe, ShardIndex::new(0), &mut source).is_err() {
            return Ok(false);
        }
        source
            .seek(SeekFrom::Start(0))
            .map_err(BackupError::Staging)?;
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .open(&partial)
            .map_err(BackupError::Staging)?;
        // A failed earlier copy may have left bytes of this stripe behind.
        out.set_len(range.start).map_err(BackupError::Staging)?;
        out.seek(SeekFrom::Start(range.start))
            .map_err(BackupError::Staging)?;
        let mut sources = [(ShardIndex::new(0), source)];
        if decode_stripe_range(&keys, stripe, &mut sources, range, &mut out).is_err() {
            return Ok(false);
        }
        out.sync_all().map_err(BackupError::Staging)?;
        Ok(true)
    })
    .await
    .map_err(|e| BackupError::Worker(e.to_string()))?
}

/// Checks a decoded snapshot: SQLite integrity, this pool, and a key the
/// recovery key opened. Returns the snapshot's active key id.
async fn validate(
    partial: &Path,
    pool: PoolId,
    keys: &BTreeMap<u32, DataKey>,
) -> Result<Result<KeyId, String>, BackupError> {
    let options = SqliteConnectOptions::new()
        .filename(partial)
        .journal_mode(SqliteJournalMode::Delete)
        .disable_statement_logging();
    let mut conn = match SqliteConnection::connect_with(&options).await {
        Ok(conn) => conn,
        Err(e) => return Ok(Err(format!("not a database: {e}"))),
    };
    let result = async {
        let check: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_all(&mut conn)
            .await?;
        if check != ["ok"] {
            return Ok(Err(format!("integrity check: {check:?}")));
        }
        let found = match keys::pool_id(&mut conn).await {
            Ok(found) => found,
            Err(e) => return Ok(Err(format!("pool identity: {e}"))),
        };
        if found != pool {
            return Ok(Err("snapshot of another pool".into()));
        }
        let envelope = match keys::active_envelope(&mut conn).await {
            Ok(Some(envelope)) => envelope,
            Ok(None) => return Ok(Err("snapshot has no keyring".into())),
            Err(e) => return Ok(Err(format!("keyring: {e}"))),
        };
        let Some(key) = keys.get(&envelope.key_id.get()) else {
            return Ok(Err("the recovery key does not open the active key".into()));
        };
        if keys::key_check(pool, envelope.key_id, key)? != *envelope.key_check() {
            return Ok(Err("keyring does not match the recovered key".into()));
        }
        Ok::<_, BackupError>(Ok(envelope.key_id))
    }
    .await;
    conn.close().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::parse_part;

    #[test]
    fn part_names_parse_strictly() {
        assert_eq!(
            parse_part("c12-ab12cd34-s3"),
            Some((12, "ab12cd34".into(), 3))
        );
        for bad in [
            "",
            "c-ab12cd34-s3",
            "12-ab12cd34-s3",
            "c12-ab12-s3",
            "c12-ab12cd34-3",
            "c12-ab12cd34-s3-x",
        ] {
            assert_eq!(parse_part(bad), None, "{bad}");
        }
    }
}
