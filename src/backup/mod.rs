//! Metadata backups and restore (M1b-5, ADR 0008).
//!
//! A **checkpoint** is a transactionally consistent snapshot of the metadata
//! database (`VACUUM INTO`), encrypted with storage format v1 as a 1+2
//! version whose data shard alone holds the whole ciphertext. Only that
//! shard is kept: each stripe becomes one self-describing part object. Its
//! header carries the identity and its trailer a MAC, so restore needs no
//! database. The pool's version id space is split: checkpoint `n` uses
//! version id `2^63 + n`, which never collides with a file version.
//!
//! **Destinations** are configurable: none, a local directory, chosen
//! accounts, or both. Each destination receives a complete copy of every
//! part plus the key envelope (the data key wrapped by the recovery key).
//! Any one intact copy restores; parts of one checkpoint may come from
//! different destinations.
//!
//! Each checkpoint and each copy is recorded before its objects are
//! written, so an interrupted backup is cleaned up at the next open. Only
//! objects named by those records are deleted. Retention keeps the newest
//! `keep_last` complete checkpoints.

mod restore;
mod runs;

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{StreamExt, stream};
use sqlx::{SqliteConnection, SqlitePool};

pub use restore::{RestoreReport, open_local_backup_dir, restore};
pub use runs::{BackupHandle, BackupRun, CheckpointInfo, CopyInfo, RunOutcome, Trigger};

use crate::hosts::{
    AccountId, Backend, BackendError, Lifecycle, LocalDisk, LocalDiskConfig, ObjectName,
};
use crate::keys::{self, Envelope, KeyError};
use crate::metadata::{
    BEGIN_READ, BEGIN_WRITE, MetadataError, MetadataStore, TransactionError, in_transaction,
};
use crate::storage::format::{
    FRAME_PLAINTEXT_LEN, FormatError, MAX_FRAMES_PER_STRIPE, PoolId, Profile, VersionIdentity,
    VersionKeys, VersionSalt, encode_stripe, hex,
};
use crate::storage::pool::{BackendSet, PoolKeys};

/// Checkpoint `n` is encoded as version `CHECKPOINT_VERSION_BASE + n`.
pub const CHECKPOINT_VERSION_BASE: u64 = 1 << 63;
/// Default frames per part: 16 MiB of snapshot per part object.
pub const DEFAULT_FRAMES_PER_PART: u32 = 256;
/// Default number of complete checkpoints kept.
pub const DEFAULT_KEEP_LAST: u32 = 7;
const MAX_KEEP_LAST: u32 = 1000;
/// Scheduled checkpoints: at most every 15 minutes, at least weekly.
pub const SCHEDULE_MINUTES: std::ops::RangeInclusive<u32> = 15..=10080;
/// Most destinations written to at once.
const PARALLEL_DESTINATIONS: usize = 8;

/// Object-name prefix of key envelopes.
pub(crate) const ENVELOPE_PREFIX: &str = "cpe-";

pub(crate) fn envelope_name(pool: PoolId, key_id: u32) -> Result<ObjectName, BackupError> {
    ObjectName::new(format!("{ENVELOPE_PREFIX}{}-k{key_id}", pool.to_hex()))
        .map_err(|e| BackupError::Corrupt(format!("envelope name: {e}")))
}

pub(crate) fn part_prefix(pool: PoolId) -> String {
    format!("cpb-{}-", pool.to_hex())
}

pub(crate) fn part_name(
    pool: PoolId,
    seq: u64,
    salt: &VersionSalt,
    stripe: u64,
) -> Result<ObjectName, BackupError> {
    ObjectName::new(format!(
        "{}c{seq}-{}-s{stripe}",
        part_prefix(pool),
        hex(&salt.as_bytes()[..4])
    ))
    .map_err(|e| BackupError::Corrupt(format!("part name: {e}")))
}

/// Tunables of [`Backups`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackupOptions {
    /// Frames (64 KiB each) per part object, 1 to 4096.
    pub frames_per_part: u32,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            frames_per_part: DEFAULT_FRAMES_PER_PART,
        }
    }
}

/// Where checkpoints go. No directory and no accounts means backups are off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupSettings {
    pub local_dir: Option<PathBuf>,
    pub accounts: Vec<AccountId>,
    pub keep_last: u32,
    /// Minutes between scheduled checkpoints; `None` means no schedule.
    pub schedule_minutes: Option<u32>,
}

/// One backup destination.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Destination {
    Local(PathBuf),
    Account(AccountId),
}

/// Outcome of one [`Backups::backup_now`].
#[derive(Debug)]
pub struct BackupReport {
    pub seq: u64,
    pub plaintext_len: u64,
    pub parts: u64,
    pub stored: Vec<Destination>,
    /// Destinations that did not receive a complete copy, and why.
    pub failed: Vec<(Destination, String)>,
    /// Checkpoints retired by retention in this run.
    pub retired: Vec<u64>,
    pub cleanup: CleanupReport,
}

/// Deletion of retired, failed, or interrupted checkpoint copies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed: u64,
    /// Copies that may still have objects (destination unreachable).
    pub remaining: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("no backup destination is configured")]
    NotConfigured,
    #[error("a backup is already running")]
    InProgress,
    #[error("backup services are already open on this metadata store")]
    AlreadyOpen,
    #[error("invalid backup directory {path}: {reason}")]
    InvalidLocalDir { path: PathBuf, reason: &'static str },
    #[error("backup directory {dir} overlaps {other}")]
    LocalDirOverlaps { dir: PathBuf, other: PathBuf },
    #[error("account {0:?} does not exist")]
    AccountNotFound(AccountId),
    #[error("account {0:?} is removed")]
    AccountRemoved(AccountId),
    #[error("keep_last must be 1 to {MAX_KEEP_LAST}")]
    InvalidKeepLast,
    #[error("the schedule must be 15 to 10080 minutes")]
    InvalidSchedule,
    #[error("invalid backup option: {0}")]
    InvalidOption(&'static str),
    #[error("the loaded key is not this pool's active key")]
    KeyMismatch,
    #[error("the state directory already holds a database: {0}")]
    StateNotEmpty(PathBuf),
    #[error("no key envelope was found at any source")]
    NoBackupFound,
    /// Envelopes were found, but none could be read; the recovery key was
    /// not tried. Sources by position.
    #[error("key envelopes were found but none could be read: {0:?}")]
    EnvelopesUnreadable(Vec<(usize, String)>),
    #[error("no checkpoint could be restored: {skipped:?}")]
    NoUsableCheckpoint { skipped: Vec<(u64, String)> },
    #[error("the recovery key opens envelopes of more than one pool")]
    AmbiguousPool,
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error(transparent)]
    Format(#[from] FormatError),
    #[error("backend: {0}")]
    Backend(#[from] BackendError),
    #[error(transparent)]
    Metadata(#[from] MetadataError),
    #[error("local staging: {0}")]
    Staging(#[source] std::io::Error),
    #[error("random number generator: {0}")]
    Random(String),
    #[error("blocking worker failed: {0}")]
    Worker(String),
    #[error("system clock is before the Unix epoch or out of range")]
    Clock,
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("corrupt metadata: {0}")]
    Corrupt(String),
    #[error("{original}; rollback also failed: {rollback}")]
    RollbackFailed {
        original: Box<BackupError>,
        rollback: sqlx::Error,
    },
}

impl TransactionError for BackupError {
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self {
        Self::RollbackFailed {
            original: Box::new(original),
            rollback,
        }
    }
}

fn now_ms() -> Result<i64, BackupError> {
    crate::clock::unix_now_ms().ok_or(BackupError::Clock)
}

fn to_i64(value: u64) -> Result<i64, BackupError> {
    i64::try_from(value).map_err(|_| BackupError::Corrupt(format!("{value} out of range")))
}

fn to_u64(value: i64) -> Result<u64, BackupError> {
    u64::try_from(value).map_err(|_| BackupError::Corrupt(format!("negative value {value}")))
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Clears and recreates a staging directory.
async fn fresh_dir(dir: &Path) -> Result<(), BackupError> {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(BackupError::Staging(e)),
    }
    // The snapshot in it is plaintext metadata.
    crate::state::create_private_dir(dir)
        .await
        .map_err(BackupError::Staging)
}

/// Makes `accounts` the backup accounts; each must exist and not be removed.
async fn replace_accounts(
    conn: &mut SqliteConnection,
    accounts: &HashSet<AccountId>,
) -> Result<(), BackupError> {
    for &account in accounts {
        let lifecycle: Option<String> =
            sqlx::query_scalar("SELECT lifecycle FROM accounts WHERE id = ?")
                .bind(account.get())
                .fetch_optional(&mut *conn)
                .await?;
        match lifecycle.as_deref() {
            None => return Err(BackupError::AccountNotFound(account)),
            Some(l) if l == Lifecycle::Removed.as_str() => {
                return Err(BackupError::AccountRemoved(account));
            }
            Some(_) => {}
        }
    }
    sqlx::query("DELETE FROM backup_accounts")
        .execute(&mut *conn)
        .await?;
    for account in accounts {
        sqlx::query("INSERT INTO backup_accounts (account_id) VALUES (?)")
            .bind(account.get())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Reads and validates the destinations and retention; the schedule is
/// read by [`Backups::settings`] only.
async fn read_settings(conn: &mut SqliteConnection) -> Result<BackupSettings, BackupError> {
    let (local_dir, keep_last): (Option<String>, i64) =
        sqlx::query_as("SELECT local_dir, keep_last FROM backup_settings WHERE singleton = 1")
            .fetch_one(&mut *conn)
            .await?;
    let accounts: Vec<i64> =
        sqlx::query_scalar("SELECT account_id FROM backup_accounts ORDER BY account_id")
            .fetch_all(&mut *conn)
            .await?;
    Ok(BackupSettings {
        local_dir: local_dir.map(PathBuf::from),
        accounts: accounts.into_iter().map(AccountId::new).collect(),
        keep_last: u32::try_from(keep_last)
            .map_err(|_| BackupError::Corrupt("keep_last".into()))?,
        schedule_minutes: None,
    })
}

/// id, seq, account, local dir, salt, stripe count.
type RawCopyRow = (i64, i64, Option<i64>, Option<String>, Vec<u8>, Option<i64>);

struct CopyRow {
    id: i64,
    seq: u64,
    destination: Destination,
    salt: VersionSalt,
    stripes: u64,
}

/// Metadata checkpoints to the configured destinations, with retention.
pub struct Backups {
    writer: SqlitePool,
    reader: SqlitePool,
    state_dir: PathBuf,
    staging: PathBuf,
    pool_id: PoolId,
    keys: PoolKeys,
    envelope: Envelope,
    backends: BackendSet,
    options: BackupOptions,
    busy: AtomicBool,
}

impl std::fmt::Debug for Backups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backups")
            .field("state_dir", &self.state_dir)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// Resets the busy flag when a backup ends, however it ends. Only an
/// in-memory flag: nothing durable depends on this drop.
struct Busy<'a>(&'a AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Backups {
    /// Opens the backup service, at most once per store, and recovers: an
    /// interrupted checkpoint is marked failed and the objects of failed and
    /// retired checkpoints are deleted where reachable.
    pub async fn open(
        store: &MetadataStore,
        keys: PoolKeys,
        backends: BackendSet,
        options: BackupOptions,
    ) -> Result<(Self, CleanupReport), BackupError> {
        if !(1..=MAX_FRAMES_PER_STRIPE).contains(&options.frames_per_part) {
            return Err(BackupError::InvalidOption(
                "frames per part must be 1 to 4096",
            ));
        }
        if !store.claim_backups() {
            return Err(BackupError::AlreadyOpen);
        }
        let (pool_id, envelope) = in_transaction(
            store.reader(),
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let pool = keys::pool_id(conn).await?;
                let envelope = keys::active_envelope(conn)
                    .await?
                    .ok_or(KeyError::NotInitialized)?;
                Ok::<_, BackupError>((pool, envelope))
            },
        )
        .await?;
        if envelope.key_id != keys.key_id()
            || keys::key_check(pool_id, keys.key_id(), keys.data_key())? != *envelope.key_check()
        {
            return Err(BackupError::KeyMismatch);
        }
        let staging = store.state_dir().join("backup-staging");
        fresh_dir(&staging).await?;
        let backups = Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
            state_dir: store.state_dir().to_path_buf(),
            staging,
            pool_id,
            keys,
            envelope,
            backends,
            options,
            busy: AtomicBool::new(false),
        };
        in_transaction(
            &backups.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query("UPDATE checkpoints SET state = 'failed' WHERE state = 'writing'")
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, BackupError>(())
            },
        )
        .await?;
        let cleanup = backups.cleanup().await?;
        Ok((backups, cleanup))
    }

    pub async fn settings(&self) -> Result<BackupSettings, BackupError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let mut settings = read_settings(conn).await?;
                let schedule: Option<i64> = sqlx::query_scalar(
                    "SELECT schedule_minutes FROM backup_settings WHERE singleton = 1",
                )
                .fetch_one(&mut *conn)
                .await?;
                settings.schedule_minutes = schedule
                    .map(u32::try_from)
                    .transpose()
                    .map_err(|_| BackupError::Corrupt("schedule_minutes".into()))?;
                Ok(settings)
            },
        )
        .await
    }

    /// Sets or clears the local backup directory. It must be an existing
    /// absolute directory outside the state directory and every account root.
    pub async fn set_local_dir(&self, dir: Option<&Path>) -> Result<(), BackupError> {
        let stored = match dir {
            None => None,
            Some(dir) => Some(self.validate_local_dir(dir).await?),
        };
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query("UPDATE backup_settings SET local_dir = ? WHERE singleton = 1")
                    .bind(stored.as_deref())
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, BackupError>(())
            },
        )
        .await
    }

    async fn validate_local_dir(&self, dir: &Path) -> Result<String, BackupError> {
        let invalid = |reason| BackupError::InvalidLocalDir {
            path: dir.to_path_buf(),
            reason,
        };
        if !dir.is_absolute() {
            return Err(invalid("not absolute"));
        }
        let canonical = tokio::fs::canonicalize(dir)
            .await
            .map_err(|_| invalid("does not exist"))?;
        if !tokio::fs::metadata(&canonical)
            .await
            .map_err(|_| invalid("unreadable"))?
            .is_dir()
        {
            return Err(invalid("not a directory"));
        }
        let state = tokio::fs::canonicalize(&self.state_dir)
            .await
            .map_err(BackupError::Staging)?;
        let mut others = vec![state];
        let roots: Vec<String> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok::<_, BackupError>(
                    sqlx::query_scalar(
                        "SELECT localdisk_root FROM accounts WHERE localdisk_root IS NOT NULL",
                    )
                    .fetch_all(&mut *conn)
                    .await?,
                )
            },
        )
        .await?;
        others.extend(roots.into_iter().map(PathBuf::from));
        if let Some(other) = others.into_iter().find(|o| overlaps(&canonical, o)) {
            return Err(BackupError::LocalDirOverlaps {
                dir: canonical,
                other,
            });
        }
        canonical
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| invalid("not valid UTF-8"))
    }

    /// Replaces every setting at once: all are checked before any changes.
    pub async fn set_settings(&self, settings: &BackupSettings) -> Result<(), BackupError> {
        let dir = match &settings.local_dir {
            None => None,
            Some(dir) => Some(self.validate_local_dir(dir).await?),
        };
        if !(1..=MAX_KEEP_LAST).contains(&settings.keep_last) {
            return Err(BackupError::InvalidKeepLast);
        }
        if settings
            .schedule_minutes
            .is_some_and(|m| !SCHEDULE_MINUTES.contains(&m))
        {
            return Err(BackupError::InvalidSchedule);
        }
        let unique: HashSet<AccountId> = settings.accounts.iter().copied().collect();
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                replace_accounts(conn, &unique).await?;
                sqlx::query(
                    "UPDATE backup_settings SET local_dir = ?, keep_last = ?, \
                     schedule_minutes = ? WHERE singleton = 1",
                )
                .bind(dir.as_deref())
                .bind(i64::from(settings.keep_last))
                .bind(settings.schedule_minutes.map(i64::from))
                .execute(&mut *conn)
                .await?;
                Ok(())
            },
        )
        .await
    }

    /// Replaces the set of accounts that receive checkpoints.
    pub async fn set_accounts(&self, accounts: &[AccountId]) -> Result<(), BackupError> {
        let unique: HashSet<AccountId> = accounts.iter().copied().collect();
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| replace_accounts(conn, &unique).await,
        )
        .await
    }

    pub async fn set_keep_last(&self, keep_last: u32) -> Result<(), BackupError> {
        if !(1..=MAX_KEEP_LAST).contains(&keep_last) {
            return Err(BackupError::InvalidKeepLast);
        }
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query("UPDATE backup_settings SET keep_last = ? WHERE singleton = 1")
                    .bind(i64::from(keep_last))
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, BackupError>(())
            },
        )
        .await
    }

    fn destination_backend(
        &self,
        destination: &Destination,
    ) -> impl std::future::Future<Output = Result<Arc<dyn Backend>, String>> + '_ {
        let destination = destination.clone();
        async move {
            match destination {
                Destination::Local(dir) => LocalDisk::open(LocalDiskConfig::new(dir))
                    .await
                    .map(|disk| Arc::new(disk) as Arc<dyn Backend>)
                    .map_err(|e| e.to_string()),
                Destination::Account(account) => {
                    self.backends.get(account).cloned().ok_or_else(|| {
                        match self.backends.unavailable().get(&account) {
                            Some(reason) => format!("account is unavailable: {reason}"),
                            None => "account has no opened backend".to_owned(),
                        }
                    })
                }
            }
        }
    }

    /// Writes a checkpoint to every configured destination, then applies
    /// retention. The checkpoint counts as complete if at least one
    /// destination holds every part.
    pub async fn backup_now(&self) -> Result<BackupReport, BackupError> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(BackupError::InProgress);
        }
        let _busy = Busy(&self.busy);
        // Destinations and retention only: a checkpoint never needs the
        // schedule.
        let settings = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| read_settings(conn).await,
        )
        .await?;
        let mut destinations: Vec<Destination> = Vec::new();
        if let Some(dir) = &settings.local_dir {
            destinations.push(Destination::Local(dir.clone()));
        }
        destinations.extend(settings.accounts.iter().map(|a| Destination::Account(*a)));
        if destinations.is_empty() {
            return Err(BackupError::NotConfigured);
        }
        let mut salt = [0u8; 32];
        getrandom::fill(&mut salt).map_err(|e| BackupError::Random(e.to_string()))?;
        let salt = VersionSalt::from_bytes(salt);
        let now = now_ms()?;
        let key_id = self.keys.key_id();

        // 1. Record the checkpoint before the snapshot, so it names itself.
        let seq = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let next: i64 = sqlx::query_scalar(
                    "SELECT MAX(COALESCE((SELECT MAX(seq) FROM checkpoints), 0), \
                     COALESCE((SELECT MAX(highest_seen_seq) FROM restores), 0)) + 1",
                )
                .fetch_one(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO checkpoints (seq, key_id, salt, state, created_at_ms) \
                     VALUES (?, ?, ?, 'writing', ?)",
                )
                .bind(next)
                .bind(i64::from(key_id.get()))
                .bind(&salt.as_bytes()[..])
                .bind(now)
                .execute(&mut *conn)
                .await?;
                to_u64(next)
            },
        )
        .await?;

        // 2. Snapshot, then record every destination before any upload.
        let snapshot = self.staging.join(format!("checkpoint-{seq}.sqlite"));
        let result = self
            .write_checkpoint(seq, salt, &snapshot, destinations)
            .await;
        let _ = tokio::fs::remove_file(&snapshot).await;
        let (plaintext_len, parts, stored, failed) = match result {
            Ok(written) => written,
            Err(e) => {
                self.fail_checkpoint(seq).await;
                return Err(e);
            }
        };
        let (retired, cleanup) = self.retire().await?;
        Ok(BackupReport {
            seq,
            plaintext_len,
            parts,
            stored,
            failed,
            retired,
            cleanup,
        })
    }

    #[allow(clippy::type_complexity)]
    async fn write_checkpoint(
        &self,
        seq: u64,
        salt: VersionSalt,
        snapshot: &Path,
        destinations: Vec<Destination>,
    ) -> Result<(u64, u64, Vec<Destination>, Vec<(Destination, String)>), BackupError> {
        let snapshot_str = snapshot
            .to_str()
            .ok_or_else(|| BackupError::Corrupt("staging path is not UTF-8".into()))?;
        sqlx::query("VACUUM INTO ?")
            .bind(snapshot_str)
            .execute(&self.reader)
            .await?;
        let len = tokio::fs::metadata(snapshot)
            .await
            .map_err(BackupError::Staging)?
            .len();
        let identity = VersionIdentity::new(
            self.pool_id,
            self.keys.key_id(),
            CHECKPOINT_VERSION_BASE + seq,
            salt,
            len,
            Profile::OneTwo,
            self.options.frames_per_part,
        )?;
        let parts = identity.stripe_count();
        let (copy_ids, unconfirmed) = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query(
                    "UPDATE checkpoints SET plaintext_len = ?, stripe_count = ? WHERE seq = ?",
                )
                .bind(to_i64(len)?)
                .bind(to_i64(parts)?)
                .bind(to_i64(seq)?)
                .execute(&mut *conn)
                .await?;
                let unconfirmed = self.backends.unconfirmed(conn).await?;
                let mut ids: Vec<i64> = Vec::new();
                for destination in &destinations {
                    let (account, dir) = match destination {
                        Destination::Account(a) => (Some(a.get()), None),
                        Destination::Local(d) => (None, d.to_str()),
                    };
                    let id: i64 = sqlx::query_scalar(
                        "INSERT INTO checkpoint_copies (seq, account_id, local_dir, state) \
                         VALUES (?, ?, ?, 'planned') RETURNING id",
                    )
                    .bind(to_i64(seq)?)
                    .bind(account)
                    .bind(dir)
                    .fetch_one(&mut *conn)
                    .await?;
                    ids.push(id);
                }
                Ok::<_, BackupError>((ids, unconfirmed))
            },
        )
        .await?;

        // 3. Envelope first, then every part, to each live destination.
        let envelope_name = envelope_name(self.pool_id, self.keys.key_id().get())?;
        let envelope_bytes = self.envelope.to_bytes();
        let mut live: Vec<(usize, Arc<dyn Backend>)> = Vec::new();
        let mut failed: Vec<(usize, String)> = Vec::new();
        for (i, destination) in destinations.iter().enumerate() {
            if matches!(destination, Destination::Account(a) if unconfirmed.contains(a)) {
                failed.push((i, "its provider account is not confirmed".to_owned()));
                continue;
            }
            let backend = match self.destination_backend(destination).await {
                Ok(backend) => backend,
                Err(reason) => {
                    failed.push((i, reason));
                    continue;
                }
            };
            match put_envelope(backend.as_ref(), &envelope_name, &envelope_bytes).await {
                Ok(()) => live.push((i, backend)),
                Err(reason) => failed.push((i, reason)),
            }
        }
        let keys = Arc::new(VersionKeys::derive(self.keys.data_key(), &identity)?);
        for stripe in 0..parts {
            if live.is_empty() {
                break;
            }
            let part = self.staging.join(format!("part-{seq}-{stripe}"));
            let encoded = encode_part(Arc::clone(&keys), stripe, snapshot, &part).await;
            let object_len = match encoded {
                Ok(len) => len,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&part).await;
                    return Err(e);
                }
            };
            let name = part_name(self.pool_id, seq, &salt, stripe)?;
            let results: Vec<(usize, Result<(), String>)> = stream::iter(live.iter())
                .map(|(i, backend)| {
                    let (part, name) = (&part, &name);
                    async move { (*i, put_part(backend.as_ref(), name, part, object_len).await) }
                })
                .buffer_unordered(PARALLEL_DESTINATIONS)
                .collect()
                .await;
            let _ = tokio::fs::remove_file(&part).await;
            for (i, result) in results {
                if let Err(reason) = result {
                    live.retain(|(j, _)| *j != i);
                    failed.push((i, format!("part {stripe}: {reason}")));
                }
            }
        }

        // 4. Record which copies are complete.
        let stored: Vec<usize> = live.iter().map(|(i, _)| *i).collect();
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                for &i in &stored {
                    sqlx::query("UPDATE checkpoint_copies SET state = 'stored' WHERE id = ?")
                        .bind(copy_ids[i])
                        .execute(&mut *conn)
                        .await?;
                }
                let state = if stored.is_empty() {
                    "failed"
                } else {
                    "complete"
                };
                sqlx::query("UPDATE checkpoints SET state = ? WHERE seq = ?")
                    .bind(state)
                    .bind(to_i64(seq)?)
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, BackupError>(())
            },
        )
        .await?;
        let stored = stored.iter().map(|&i| destinations[i].clone()).collect();
        let failed = failed
            .into_iter()
            .map(|(i, reason)| (destinations[i].clone(), reason))
            .collect();
        Ok((len, parts, stored, failed))
    }

    /// Marks a checkpoint that failed locally as failed and deletes what it
    /// uploaded. Best effort: [`Backups::open`] repeats both.
    async fn fail_checkpoint(&self, seq: u64) {
        let marked = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query(
                    "UPDATE checkpoints SET state = 'failed' WHERE seq = ? AND state = 'writing'",
                )
                .bind(to_i64(seq)?)
                .execute(&mut *conn)
                .await?;
                Ok::<_, BackupError>(())
            },
        )
        .await;
        if marked.is_ok() {
            let _ = self.cleanup().await;
        }
    }

    /// Retires complete checkpoints beyond `keep_last`, then deletes the
    /// objects of retired and failed checkpoints.
    async fn retire(&self) -> Result<(Vec<u64>, CleanupReport), BackupError> {
        let retired = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let keep = read_settings(conn).await?.keep_last;
                let old: Vec<i64> = sqlx::query_scalar(
                    "SELECT seq FROM checkpoints WHERE state = 'complete' \
                     ORDER BY seq DESC LIMIT -1 OFFSET ?",
                )
                .bind(i64::from(keep))
                .fetch_all(&mut *conn)
                .await?;
                for seq in &old {
                    sqlx::query("UPDATE checkpoints SET state = 'retired' WHERE seq = ?")
                        .bind(seq)
                        .execute(&mut *conn)
                        .await?;
                }
                old.into_iter().map(to_u64).collect::<Result<Vec<_>, _>>()
            },
        )
        .await?;
        let cleanup = self.cleanup().await?;
        Ok((retired, cleanup))
    }

    /// Deletes every part of copies that belong to failed or retired
    /// checkpoints and may still exist.
    async fn cleanup(&self) -> Result<CleanupReport, BackupError> {
        let rows: Vec<RawCopyRow> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok::<_, BackupError>(
                    sqlx::query_as(
                        "SELECT c.id, c.seq, c.account_id, c.local_dir, k.salt, k.stripe_count \
                             FROM checkpoint_copies c JOIN checkpoints k ON k.seq = c.seq \
                             WHERE k.state IN ('failed', 'retired') AND c.state <> 'absent' \
                             ORDER BY c.id",
                    )
                    .fetch_all(&mut *conn)
                    .await?,
                )
            },
        )
        .await?;
        let mut copies = Vec::new();
        for (id, seq, account, dir, salt, stripes) in rows {
            let destination = match (account, dir) {
                (Some(a), None) => Destination::Account(AccountId::new(a)),
                (None, Some(d)) => Destination::Local(PathBuf::from(d)),
                _ => return Err(BackupError::Corrupt("copy without one destination".into())),
            };
            let salt: [u8; 32] = salt
                .try_into()
                .map_err(|_| BackupError::Corrupt("checkpoint salt".into()))?;
            copies.push(CopyRow {
                id,
                seq: to_u64(seq)?,
                destination,
                salt: VersionSalt::from_bytes(salt),
                stripes: to_u64(stripes.unwrap_or(0))?,
            });
        }
        let mut report = CleanupReport::default();
        let mut removed_ids = Vec::new();
        for copy in &copies {
            if self.delete_copy(copy).await? {
                removed_ids.push(copy.id);
                report.removed += 1;
            } else {
                report.remaining += 1;
            }
        }
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                for id in &removed_ids {
                    sqlx::query("UPDATE checkpoint_copies SET state = 'absent' WHERE id = ?")
                        .bind(id)
                        .execute(&mut *conn)
                        .await?;
                }
                Ok::<_, BackupError>(())
            },
        )
        .await?;
        Ok(report)
    }

    /// Deletes the parts of one copy; true if none is left.
    async fn delete_copy(&self, copy: &CopyRow) -> Result<bool, BackupError> {
        let Ok(backend) = self.destination_backend(&copy.destination).await else {
            return Ok(false);
        };
        let mut all = true;
        for stripe in 0..copy.stripes {
            let name = part_name(self.pool_id, copy.seq, &copy.salt, stripe)?;
            match backend.delete(&name).await {
                Ok(()) | Err(BackendError::NotFound) => {}
                Err(_) => all = false,
            }
        }
        Ok(all)
    }
}

/// Stores the envelope unless an identical one is already there.
async fn put_envelope(
    backend: &dyn Backend,
    name: &ObjectName,
    bytes: &[u8],
) -> Result<(), String> {
    let mut body = bytes;
    match backend.put(name, bytes.len() as u64, &mut body).await {
        Ok(_) => return Ok(()),
        Err(e) if !e.put_needs_reconciliation() => return Err(format!("envelope: {e}")),
        // Something may be stored under the name: read it back.
        Err(_) => {}
    }
    let mut existing = Vec::new();
    backend
        .get(name, 0..bytes.len() as u64, &mut existing)
        .await
        .map_err(|e| format!("envelope check: {e}"))?;
    let head = backend
        .head(name)
        .await
        .map_err(|e| format!("envelope check: {e}"))?;
    if existing == bytes && head.len == bytes.len() as u64 {
        Ok(())
    } else {
        Err("a different envelope exists under this pool's name".into())
    }
}

async fn put_part(
    backend: &dyn Backend,
    name: &ObjectName,
    path: &Path,
    len: u64,
) -> Result<(), String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("staging: {e}"))?;
    match backend.put(name, len, &mut file).await {
        Ok(stored) if stored.len == len => Ok(()),
        Ok(_) => Err("stored length differs".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Encodes one part (the data shard of one 1+2 stripe) of the snapshot.
async fn encode_part(
    keys: Arc<VersionKeys>,
    stripe: u64,
    snapshot: &Path,
    part: &Path,
) -> Result<u64, BackupError> {
    let (snapshot, part) = (snapshot.to_path_buf(), part.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let range = keys.identity().stripe_plaintext_range(stripe)?;
        let mut source = std::fs::File::open(&snapshot).map_err(BackupError::Staging)?;
        source
            .seek(SeekFrom::Start(range.start))
            .map_err(BackupError::Staging)?;
        let mut plaintext = std::io::BufReader::with_capacity(FRAME_PLAINTEXT_LEN, source)
            .take(range.end - range.start);
        let file = std::fs::File::create_new(&part).map_err(BackupError::Staging)?;
        // Parity shards are computed by the encoder but not kept: every
        // destination holds the whole data shard.
        let mut shards: Vec<Box<dyn std::io::Write>> = vec![
            Box::new(file),
            Box::new(std::io::sink()),
            Box::new(std::io::sink()),
        ];
        let encoded = encode_stripe(&keys, stripe, &mut plaintext, &mut shards)?;
        let first = encoded
            .first()
            .ok_or_else(|| BackupError::Corrupt("encoder returned no shard".into()))?;
        Ok(first.object_len)
    })
    .await
    .map_err(|e| BackupError::Worker(e.to_string()))?
}

/// Reads a whole small object into memory (envelopes only).
pub(crate) async fn read_small(
    backend: &dyn Backend,
    name: &ObjectName,
    len: u64,
) -> Result<Vec<u8>, BackendError> {
    let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    backend.get(name, 0..len, &mut out).await?;
    Ok(out)
}
