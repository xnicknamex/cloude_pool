//! Data-key storage and recovery (M1b-5, ADR 0008).
//!
//! - The **data key** (256 random bits) lives in the key file `data.key` in
//!   the state directory, readable by the owner only. The daemon starts
//!   unattended. The key file is never part of a backup.
//! - The **recovery key** (256 random bits) is shown once, when keys are
//!   initialized, as 55 base32 characters with a checksum. It is stored
//!   nowhere.
//! - The **envelope** is the data key wrapped by the recovery key
//!   (AES-256-GCM under an HKDF-SHA256 key-encryption key). It is stored in
//!   the database and next to every backup, so the recovery key alone
//!   recovers the data key when the key file or the whole server is gone.
//!
//! The recovery key is a full-strength random key, not a password, so HKDF
//! suffices; no password hashing is involved. Owner login (M2) is separate:
//! resetting a password never touches these keys.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{AeadInOut, Nonce, Tag};
use aes_gcm::{Aes256Gcm, KeyInit};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use zeroize::Zeroizing;

use crate::metadata::{BEGIN_READ, BEGIN_WRITE, MetadataStore, TransactionError, in_transaction};
use crate::storage::format::{DataKey, KeyId, PoolId};
use crate::storage::pool::PoolKeys;

/// Name of the key file in the state directory.
pub const KEYFILE_NAME: &str = "data.key";
/// The first data key's id.
pub const FIRST_KEY_ID: KeyId = KeyId::new(1);

const KEYFILE_MAGIC: &[u8; 8] = b"CLPKEYF1";
const KEYFILE_LEN: usize = 8 + 16 + 4 + 32 + 32;
const ENVELOPE_MAGIC: &[u8; 8] = b"CLPENVL1";
/// Length of a serialized envelope.
pub const ENVELOPE_LEN: usize = 8 + 16 + 4 + 12 + 32 + 16 + 32;
const KEK_LABEL: &[u8] = b"cloude_pool recovery kek v1";
const CHECK_LABEL: &[u8] = b"cloude_pool key check v1";
/// Crockford base32: no I, L, O, U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const RECOVERY_TEXT_LEN: usize = 55;

#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("keys are already initialized for this pool")]
    AlreadyInitialized,
    #[error("no data key exists yet; initialize keys first")]
    NotInitialized,
    #[error("the key file {0} is missing; recover it with the recovery key")]
    KeyfileMissing(PathBuf),
    #[error("the key file is damaged: {0}")]
    KeyfileCorrupt(&'static str),
    #[error("the key file belongs to another pool or key")]
    KeyfileMismatch,
    #[error("the key file {0} is readable by other users; allow the owner only")]
    KeyfilePermissions(PathBuf),
    #[error(
        "the key file {0} is damaged or belongs to another pool and may be the last copy of \
         its key; move it to a safe place first"
    )]
    KeyfileOccupied(PathBuf),
    #[error("the recovery key could not be shown, so no keys were created: {0}")]
    RecoveryKeyNotShown(#[source] std::io::Error),
    #[error("a recovery key has {RECOVERY_TEXT_LEN} characters from 0-9 and A-Z (no I, L, O, U)")]
    RecoveryKeyFormat,
    #[error("the recovery key has a typo (checksum mismatch)")]
    RecoveryKeyChecksum,
    #[error("the recovery key does not open this envelope")]
    WrongRecoveryKey,
    #[error("the envelope is damaged: {0}")]
    EnvelopeCorrupt(&'static str),
    #[error("random number generator: {0}")]
    Random(String),
    #[error("cryptographic operation failed: {0}")]
    Crypto(&'static str),
    #[error("key file I/O: {0}")]
    Io(#[source] std::io::Error),
    #[error("system clock is before the Unix epoch or out of range")]
    Clock,
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("corrupt metadata: {0}")]
    Corrupt(String),
    #[error("{original}; rollback also failed: {rollback}")]
    RollbackFailed {
        original: Box<KeyError>,
        rollback: sqlx::Error,
    },
}

impl TransactionError for KeyError {
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self {
        Self::RollbackFailed {
            original: Box::new(original),
            rollback,
        }
    }
}

pub(crate) fn random<const N: usize>() -> Result<Zeroizing<[u8; N]>, KeyError> {
    let mut bytes = Zeroizing::new([0u8; N]);
    getrandom::fill(bytes.as_mut_slice()).map_err(|e| KeyError::Random(e.to_string()))?;
    Ok(bytes)
}

pub(crate) fn hkdf32(
    salt: &[u8],
    ikm: &[u8],
    info: &[&[u8]],
) -> Result<Zeroizing<[u8; 32]>, KeyError> {
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand_multi_info(info, out.as_mut_slice())
        .map_err(|_| KeyError::Crypto("HKDF expand"))?;
    Ok(out)
}

/// Identifies a data key without revealing it: HKDF of the key.
pub(crate) fn key_check(pool: PoolId, key_id: KeyId, key: &DataKey) -> Result<[u8; 32], KeyError> {
    let check = hkdf32(
        pool.as_bytes(),
        key.expose(),
        &[CHECK_LABEL, &key_id.get().to_be_bytes()],
    )?;
    Ok(*check)
}

/// The owner's recovery key. Shown once; never stored by the pool.
pub struct RecoveryKey(Zeroizing<[u8; 32]>);

impl fmt::Debug for RecoveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryKey(..)")
    }
}

impl RecoveryKey {
    fn generate() -> Result<Self, KeyError> {
        Ok(Self(random::<32>()?))
    }

    /// The text to write down: 55 characters in groups of five. Two
    /// checksum bytes catch typos.
    pub fn to_text(&self) -> Zeroizing<String> {
        let mut raw = Zeroizing::new([0u8; 34]);
        raw[..32].copy_from_slice(self.0.as_slice());
        let sum = Sha256::digest(self.0.as_slice());
        raw[32..].copy_from_slice(&sum[..2]);
        let mut text = Zeroizing::new(String::with_capacity(RECOVERY_TEXT_LEN + 10));
        let (mut acc, mut bits, mut emitted) = (0u32, 0u32, 0usize);
        let mut push = |v: u32, text: &mut String| {
            if emitted > 0 && emitted % 5 == 0 {
                text.push('-');
            }
            text.push(char::from(ALPHABET[v as usize]));
            emitted += 1;
        };
        for &byte in raw.iter() {
            acc = (acc << 8) | u32::from(byte);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                push((acc >> bits) & 31, &mut text);
            }
        }
        if bits > 0 {
            push((acc << (5 - bits)) & 31, &mut text);
        }
        text
    }

    /// Parses the written-down text. Case, spaces, and dashes do not matter;
    /// `I`/`L` read as 1 and `O` as 0.
    pub fn parse(text: &str) -> Result<Self, KeyError> {
        let mut raw = Zeroizing::new([0u8; 34]);
        let (mut acc, mut bits, mut out, mut chars) = (0u32, 0u32, 0usize, 0usize);
        for c in text.chars() {
            if c == '-' || c.is_whitespace() {
                continue;
            }
            let c = match c.to_ascii_uppercase() {
                'I' | 'L' => '1',
                'O' => '0',
                other => other,
            };
            let value = ALPHABET
                .iter()
                .position(|&a| char::from(a) == c)
                .ok_or(KeyError::RecoveryKeyFormat)?;
            chars += 1;
            if chars > RECOVERY_TEXT_LEN {
                return Err(KeyError::RecoveryKeyFormat);
            }
            acc = ((acc << 5) | value as u32) & 0xfff;
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                if out < raw.len() {
                    raw[out] = (acc >> bits) as u8;
                }
                out += 1;
            }
        }
        // 55 characters carry 275 bits: 34 bytes and 3 zero bits.
        if chars != RECOVERY_TEXT_LEN || out != raw.len() || acc & ((1 << bits) - 1) != 0 {
            return Err(KeyError::RecoveryKeyFormat);
        }
        let sum = Sha256::digest(&raw[..32]);
        if sum[..2] != raw[32..] {
            return Err(KeyError::RecoveryKeyChecksum);
        }
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&raw[..32]);
        Ok(Self(key))
    }

    fn kek(&self, pool: PoolId, key_id: KeyId) -> Result<Aes256Gcm, KeyError> {
        let kek = hkdf32(
            pool.as_bytes(),
            self.0.as_slice(),
            &[KEK_LABEL, &key_id.get().to_be_bytes()],
        )?;
        Aes256Gcm::new_from_slice(kek.as_slice()).map_err(|_| KeyError::Crypto("AES key length"))
    }
}

/// A data key wrapped by the recovery key, with the pool and key it
/// belongs to. Safe to store next to backups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub pool: PoolId,
    pub key_id: KeyId,
    nonce: [u8; 12],
    wrapped: [u8; 32],
    tag: [u8; 16],
    key_check: [u8; 32],
}

impl Envelope {
    fn aad(pool: PoolId, key_id: KeyId) -> [u8; 28] {
        let mut aad = [0u8; 28];
        aad[..8].copy_from_slice(ENVELOPE_MAGIC);
        aad[8..24].copy_from_slice(pool.as_bytes());
        aad[24..].copy_from_slice(&key_id.get().to_be_bytes());
        aad
    }

    pub(crate) fn seal(
        pool: PoolId,
        key_id: KeyId,
        key: &DataKey,
        recovery: &RecoveryKey,
    ) -> Result<Self, KeyError> {
        let nonce = *random::<12>()?;
        let mut wrapped = *key.expose();
        let tag = recovery
            .kek(pool, key_id)?
            .encrypt_inout_detached(
                &Nonce::<Aes256Gcm>::from(nonce),
                &Self::aad(pool, key_id),
                wrapped.as_mut_slice().into(),
            )
            .map_err(|_| KeyError::Crypto("AES-GCM seal"))?;
        let mut tag_bytes = [0u8; 16];
        tag_bytes.copy_from_slice(tag.as_slice());
        Ok(Self {
            pool,
            key_id,
            nonce,
            wrapped,
            tag: tag_bytes,
            key_check: key_check(pool, key_id, key)?,
        })
    }

    /// Unwraps the data key; fails unless `recovery` is the right key and
    /// the envelope is intact.
    pub fn open(&self, recovery: &RecoveryKey) -> Result<DataKey, KeyError> {
        let mut key = Zeroizing::new(self.wrapped);
        let tag = Tag::<Aes256Gcm>::try_from(&self.tag[..])
            .map_err(|_| KeyError::EnvelopeCorrupt("tag"))?;
        recovery
            .kek(self.pool, self.key_id)?
            .decrypt_inout_detached(
                &Nonce::<Aes256Gcm>::from(self.nonce),
                &Self::aad(self.pool, self.key_id),
                key.as_mut_slice().into(),
                &tag,
            )
            .map_err(|_| KeyError::WrongRecoveryKey)?;
        let key = DataKey::from_secret(key);
        if key_check(self.pool, self.key_id, &key)? != self.key_check {
            return Err(KeyError::EnvelopeCorrupt("key check"));
        }
        Ok(key)
    }

    pub fn key_check(&self) -> &[u8; 32] {
        &self.key_check
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ENVELOPE_LEN);
        out.extend_from_slice(&Self::aad(self.pool, self.key_id));
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.wrapped);
        out.extend_from_slice(&self.tag);
        out.extend_from_slice(&self.key_check);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        if bytes.len() != ENVELOPE_LEN {
            return Err(KeyError::EnvelopeCorrupt("length"));
        }
        if &bytes[..8] != ENVELOPE_MAGIC {
            return Err(KeyError::EnvelopeCorrupt("magic"));
        }
        let field = |at: usize, len: usize| &bytes[at..at + len];
        let copy = |dst: &mut [u8], at: usize| dst.copy_from_slice(field(at, dst.len()));
        let mut pool = [0u8; 16];
        copy(&mut pool, 8);
        let mut id = [0u8; 4];
        copy(&mut id, 24);
        let mut envelope = Self {
            pool: PoolId::from_bytes(pool),
            key_id: KeyId::new(u32::from_be_bytes(id)),
            nonce: [0; 12],
            wrapped: [0; 32],
            tag: [0; 16],
            key_check: [0; 32],
        };
        copy(&mut envelope.nonce, 28);
        copy(&mut envelope.wrapped, 40);
        copy(&mut envelope.tag, 72);
        copy(&mut envelope.key_check, 88);
        Ok(envelope)
    }
}

/// Writes the key file atomically with owner-only permissions.
pub(crate) fn write_keyfile(
    state_dir: &Path,
    pool: PoolId,
    key_id: KeyId,
    key: &DataKey,
) -> Result<(), KeyError> {
    let mut contents = Zeroizing::new(Vec::with_capacity(KEYFILE_LEN));
    contents.extend_from_slice(KEYFILE_MAGIC);
    contents.extend_from_slice(pool.as_bytes());
    contents.extend_from_slice(&key_id.get().to_be_bytes());
    contents.extend_from_slice(key.expose());
    let sum = Sha256::digest(&contents[..]);
    contents.extend_from_slice(&sum);
    let tmp = state_dir.join(format!("{KEYFILE_NAME}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(KeyError::Io)?;
    #[cfg(unix)]
    {
        // A pre-existing temporary file keeps its old mode; reset it.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(KeyError::Io)?;
    }
    file.write_all(&contents).map_err(KeyError::Io)?;
    file.sync_all().map_err(KeyError::Io)?;
    drop(file);
    std::fs::rename(&tmp, state_dir.join(KEYFILE_NAME)).map_err(KeyError::Io)?;
    #[cfg(unix)]
    std::fs::File::open(state_dir)
        .and_then(|dir| dir.sync_all())
        .map_err(KeyError::Io)?;
    Ok(())
}

/// Fails unless a new key file for `pool` may be written: there is none, or
/// it is this pool's own. Any other file may be the last copy of a key.
pub(crate) fn check_keyfile_replaceable(state_dir: &Path, pool: PoolId) -> Result<(), KeyError> {
    match read_keyfile(state_dir) {
        Ok((found, _, _)) if found == pool => Ok(()),
        Err(KeyError::KeyfileMissing(_)) => Ok(()),
        Ok(_) | Err(KeyError::KeyfileCorrupt(_)) => {
            Err(KeyError::KeyfileOccupied(state_dir.join(KEYFILE_NAME)))
        }
        Err(e) => Err(e),
    }
}

/// Reads and checks the key file.
pub(crate) fn read_keyfile(state_dir: &Path) -> Result<(PoolId, KeyId, DataKey), KeyError> {
    let path = state_dir.join(KEYFILE_NAME);
    let contents = match std::fs::read(&path) {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(KeyError::KeyfileMissing(path));
        }
        Err(e) => return Err(KeyError::Io(e)),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .map_err(KeyError::Io)?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(KeyError::KeyfilePermissions(path));
        }
    }
    if contents.len() != KEYFILE_LEN {
        return Err(KeyError::KeyfileCorrupt("length"));
    }
    if &contents[..8] != KEYFILE_MAGIC {
        return Err(KeyError::KeyfileCorrupt("magic"));
    }
    if Sha256::digest(&contents[..60])[..] != contents[60..] {
        return Err(KeyError::KeyfileCorrupt("checksum"));
    }
    let mut pool = [0u8; 16];
    pool.copy_from_slice(&contents[8..24]);
    let mut id = [0u8; 4];
    id.copy_from_slice(&contents[24..28]);
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&contents[28..60]);
    let key = DataKey::from_secret(key);
    Ok((
        PoolId::from_bytes(pool),
        KeyId::new(u32::from_be_bytes(id)),
        key,
    ))
}

pub(crate) async fn pool_id(conn: &mut SqliteConnection) -> Result<PoolId, KeyError> {
    let raw: Vec<u8> = sqlx::query_scalar("SELECT pool_id FROM pool_identity WHERE singleton = 1")
        .fetch_one(&mut *conn)
        .await?;
    let bytes: [u8; 16] = raw
        .try_into()
        .map_err(|_| KeyError::Corrupt("pool id is not 16 bytes".into()))?;
    Ok(PoolId::from_bytes(bytes))
}

/// The newest keyring entry: (key id, envelope).
pub(crate) async fn active_envelope(
    conn: &mut SqliteConnection,
) -> Result<Option<Envelope>, KeyError> {
    let row: Option<(i64, Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT key_id, envelope, key_check FROM keyring ORDER BY key_id DESC LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some((key_id, bytes, check)) = row else {
        return Ok(None);
    };
    let envelope = Envelope::from_bytes(&bytes)?;
    if i64::from(envelope.key_id.get()) != key_id || envelope.key_check[..] != check[..] {
        return Err(KeyError::Corrupt(
            "keyring row disagrees with its envelope".into(),
        ));
    }
    Ok(Some(envelope))
}

/// Key initialization, loading, and key-file recovery over a store.
#[derive(Debug, Clone)]
pub struct Keyring {
    writer: SqlitePool,
    reader: SqlitePool,
    state_dir: PathBuf,
}

impl Keyring {
    pub fn new(store: &MetadataStore) -> Self {
        Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
            state_dir: store.state_dir().to_path_buf(),
        }
    }

    /// Creates the pool's first data key, writes the key file, and returns
    /// the recovery key. Show it to the owner once; it is stored nowhere.
    /// Fails if keys already exist, or if the key file is another pool's.
    pub async fn initialize(&self) -> Result<(PoolKeys, RecoveryKey), KeyError> {
        self.initialize_showing(|_| Ok(())).await
    }

    /// [`Keyring::initialize`] that calls `show` with the recovery key just
    /// before the keys are committed. If it fails, no keys exist and
    /// initialization can be repeated. The key is valid only once this
    /// returns `Ok`.
    pub async fn initialize_showing(
        &self,
        show: impl FnOnce(&RecoveryKey) -> std::io::Result<()>,
    ) -> Result<(PoolKeys, RecoveryKey), KeyError> {
        let now = crate::clock::unix_now_ms().ok_or(KeyError::Clock)?;
        let state_dir = self.state_dir.clone();
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                if active_envelope(conn).await?.is_some() {
                    return Err(KeyError::AlreadyInitialized);
                }
                let pool = pool_id(conn).await?;
                let key = DataKey::from_secret(random::<32>()?);
                let recovery = RecoveryKey::generate()?;
                let envelope = Envelope::seal(pool, FIRST_KEY_ID, &key, &recovery)?;
                sqlx::query(
                    "INSERT INTO keyring (key_id, envelope, key_check, created_at_ms) \
                     VALUES (?, ?, ?, ?)",
                )
                .bind(i64::from(FIRST_KEY_ID.get()))
                .bind(envelope.to_bytes())
                .bind(&envelope.key_check[..])
                .bind(now)
                .execute(&mut *conn)
                .await?;
                // Written inside the transaction: if it fails, no keyring row
                // exists. This pool's key file without a row is overwritten
                // next time.
                let file_key = key.clone();
                tokio::task::spawn_blocking(move || {
                    check_keyfile_replaceable(&state_dir, pool)?;
                    write_keyfile(&state_dir, pool, FIRST_KEY_ID, &file_key)
                })
                .await
                .map_err(|e| KeyError::Corrupt(format!("key file worker: {e}")))??;
                show(&recovery).map_err(KeyError::RecoveryKeyNotShown)?;
                Ok((PoolKeys::new(FIRST_KEY_ID, key), recovery))
            },
        )
        .await
    }

    /// Loads the data key from the key file and checks that it belongs to
    /// this pool and keyring.
    pub async fn load(&self) -> Result<PoolKeys, KeyError> {
        let envelope = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let envelope = active_envelope(conn)
                    .await?
                    .ok_or(KeyError::NotInitialized)?;
                let pool = pool_id(conn).await?;
                if envelope.pool != pool {
                    return Err(KeyError::Corrupt("envelope of another pool".into()));
                }
                Ok(envelope)
            },
        )
        .await?;
        let dir = self.state_dir.clone();
        let (pool, key_id, key) = tokio::task::spawn_blocking(move || read_keyfile(&dir))
            .await
            .map_err(|e| KeyError::Corrupt(format!("key file worker: {e}")))??;
        if pool != envelope.pool
            || key_id != envelope.key_id
            || key_check(pool, key_id, &key)? != envelope.key_check
        {
            return Err(KeyError::KeyfileMismatch);
        }
        Ok(PoolKeys::new(key_id, key))
    }

    /// Rewrites a lost or damaged key file from the stored envelope and the
    /// owner's recovery key.
    pub async fn recover_keyfile(&self, recovery: &RecoveryKey) -> Result<PoolKeys, KeyError> {
        let envelope = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                active_envelope(conn).await?.ok_or(KeyError::NotInitialized)
            },
        )
        .await?;
        let key = envelope.open(recovery)?;
        let (dir, pool, key_id, file_key) = (
            self.state_dir.clone(),
            envelope.pool,
            envelope.key_id,
            key.clone(),
        );
        tokio::task::spawn_blocking(move || write_keyfile(&dir, pool, key_id, &file_key))
            .await
            .map_err(|e| KeyError::Corrupt(format!("key file worker: {e}")))??;
        Ok(PoolKeys::new(key_id, key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_key_text_round_trips_and_catches_typos() {
        let key = RecoveryKey::generate().unwrap_or_else(|e| panic!("{e}"));
        let text = key.to_text();
        assert_eq!(text.len(), RECOVERY_TEXT_LEN + 10);
        assert_eq!(text.split('-').count(), 11);
        let parsed = RecoveryKey::parse(&text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(parsed.0[..], key.0[..]);
        // Lowercase, spaces, and look-alike letters are accepted.
        let relaxed = text
            .to_lowercase()
            .replace('-', " ")
            .replace('1', "l")
            .replace('0', "o");
        let parsed = RecoveryKey::parse(&relaxed).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(parsed.0[..], key.0[..]);
        // Changing any one character is detected.
        let compact: Vec<char> = text.chars().filter(|c| *c != '-').collect();
        for at in [0, 17, 40, 54] {
            let mut typo = compact.clone();
            typo[at] = if typo[at] == 'A' { 'B' } else { 'A' };
            let typo: String = typo.into_iter().collect();
            assert!(RecoveryKey::parse(&typo).is_err(), "typo at {at}");
        }
        for bad in ["", "ABC", &format!("{}X", *text), "U".repeat(55).as_str()] {
            assert!(RecoveryKey::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(format!("{key:?}"), "RecoveryKey(..)");
    }

    #[test]
    fn envelopes_open_only_with_their_recovery_key_and_intact() {
        let pool = PoolId::from_bytes([5; 16]);
        let key = DataKey::from_bytes([9; 32]);
        let recovery = RecoveryKey::generate().unwrap_or_else(|e| panic!("{e}"));
        let other = RecoveryKey::generate().unwrap_or_else(|e| panic!("{e}"));
        let envelope =
            Envelope::seal(pool, FIRST_KEY_ID, &key, &recovery).unwrap_or_else(|e| panic!("{e}"));
        let bytes = envelope.to_bytes();
        assert_eq!(bytes.len(), ENVELOPE_LEN);
        let parsed = Envelope::from_bytes(&bytes).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(parsed, envelope);
        let opened = parsed.open(&recovery).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(opened.expose(), key.expose());
        assert!(matches!(
            parsed.open(&other),
            Err(KeyError::WrongRecoveryKey)
        ));
        // Any flipped byte (pool, key id, nonce, wrapped key, tag, check) fails.
        for at in [8, 24, 30, 50, 80, 100] {
            let mut damaged = bytes.clone();
            damaged[at] ^= 1;
            let result = Envelope::from_bytes(&damaged).and_then(|e| e.open(&recovery));
            assert!(result.is_err(), "byte {at}");
        }
        assert!(Envelope::from_bytes(&bytes[1..]).is_err());
    }
}
