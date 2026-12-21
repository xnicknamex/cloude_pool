//! Data keys, per-version key derivation, frame sealing, and shard MACs.
//!
//! The pool data key never encrypts anything directly. For each version,
//! HKDF-SHA256 (salt = the version's random 32-byte salt, IKM = data key,
//! info = label, pool id, key id, version id) yields a 32-byte AES-256-GCM key
//! and a 32-byte HMAC-SHA256 key. Each frame's nonce is its frame index, which
//! is unique within the version; the fresh salt makes the key unique even if
//! a version id is ever reused (for example after a restore).

use std::fmt;

use aes_gcm::aead::{AeadInOut, Nonce, Tag};
use aes_gcm::{Aes256Gcm, KeyInit};
use hkdf::Hkdf;
use hmac::Hmac;
use sha2::Sha256;
use zeroize::Zeroizing;

use super::layout::{TAG_LEN, VersionIdentity};
use super::{FORMAT_VERSION, FormatError};

const KDF_LABEL: &[u8] = b"cloude_pool format v1 version keys";
const FRAME_AAD_MAGIC: &[u8; 8] = b"CLPFRAME";
/// Cipher identifier written into headers and frame AAD.
pub(crate) const CIPHER_AES_256_GCM: u8 = 1;

pub(crate) type ShardMac = Hmac<Sha256>;

/// A pool's 256-bit data key. Wiped from memory on drop and never printed.
#[derive(Clone)]
pub struct DataKey(Zeroizing<[u8; 32]>);

impl DataKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// From a key already held in wiped memory, without a plain copy in
    /// between. A move may still leave bytes on the stack; zeroize cannot
    /// prevent that.
    pub fn from_secret(bytes: Zeroizing<[u8; 32]>) -> Self {
        Self(bytes)
    }

    /// The raw key, for wrapping and the key file only.
    pub(crate) fn expose(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for DataKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DataKey(..)")
    }
}

/// Identifies which data key encrypted a version, so keys can rotate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyId(u32);

impl KeyId {
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Random identity of one pool; shards of another pool never decode here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PoolId([u8; 16]);

impl PoolId {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Lowercase hexadecimal, as used in object names.
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }
}

/// Lowercase hexadecimal of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// Fresh random salt generated once per staged version. A salt is bound to
/// one immutable plaintext: re-staging different bytes needs a new salt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VersionSalt([u8; 32]);

impl VersionSalt {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Keys for one version, bound to its identity.
pub struct VersionKeys {
    identity: VersionIdentity,
    cipher: Aes256Gcm,
    mac_key: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for VersionKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VersionKeys")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl VersionKeys {
    pub fn derive(data_key: &DataKey, identity: &VersionIdentity) -> Result<Self, FormatError> {
        let kdf = Hkdf::<Sha256>::new(Some(identity.salt().as_bytes()), data_key.0.as_slice());
        let mut okm = Zeroizing::new([0u8; 64]);
        kdf.expand_multi_info(
            &[
                KDF_LABEL,
                identity.pool_id().as_bytes(),
                &identity.key_id().get().to_be_bytes(),
                &identity.version_id().to_be_bytes(),
            ],
            okm.as_mut_slice(),
        )
        .map_err(|_| FormatError::Crypto("HKDF expand"))?;
        let cipher = Aes256Gcm::new_from_slice(&okm[..32])
            .map_err(|_| FormatError::Crypto("AES key length"))?;
        let mut mac_key = Zeroizing::new([0u8; 32]);
        mac_key.copy_from_slice(&okm[32..]);
        Ok(Self {
            identity: *identity,
            cipher,
            mac_key,
        })
    }

    pub fn identity(&self) -> &VersionIdentity {
        &self.identity
    }

    fn nonce(frame: u64) -> Nonce<Aes256Gcm> {
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&frame.to_be_bytes());
        Nonce::<Aes256Gcm>::from(nonce)
    }

    /// Binds the format, key, pool, version, total length, and position, so
    /// a frame cannot be moved, truncated away, or replayed into another
    /// version even when headers are not checked (ranged reads).
    fn aad(&self, frame: u64) -> [u8; 56] {
        let id = &self.identity;
        let mut aad = [0u8; 56];
        aad[0..8].copy_from_slice(FRAME_AAD_MAGIC);
        aad[8..10].copy_from_slice(&FORMAT_VERSION.to_be_bytes());
        aad[10] = CIPHER_AES_256_GCM;
        aad[12..16].copy_from_slice(&id.key_id().get().to_be_bytes());
        aad[16..32].copy_from_slice(id.pool_id().as_bytes());
        aad[32..40].copy_from_slice(&id.version_id().to_be_bytes());
        aad[40..48].copy_from_slice(&id.plaintext_len().to_be_bytes());
        aad[48..56].copy_from_slice(&frame.to_be_bytes());
        aad
    }

    /// Encrypts one frame in place and returns its tag.
    pub(crate) fn seal_frame(
        &self,
        frame: u64,
        plaintext: &mut [u8],
    ) -> Result<[u8; TAG_LEN], FormatError> {
        let tag = self
            .cipher
            .encrypt_inout_detached(&Self::nonce(frame), &self.aad(frame), plaintext.into())
            .map_err(|_| FormatError::Crypto("AES-GCM seal"))?;
        let mut out = [0u8; TAG_LEN];
        out.copy_from_slice(tag.as_slice());
        Ok(out)
    }

    /// Authenticates and decrypts one frame in place. On failure the buffer
    /// must not be exposed.
    pub(crate) fn open_frame(
        &self,
        frame: u64,
        ciphertext: &mut [u8],
        tag: &[u8],
    ) -> Result<(), FormatError> {
        let tag = Tag::<Aes256Gcm>::try_from(tag)
            .map_err(|_| FormatError::FrameAuthentication { frame })?;
        self.cipher
            .decrypt_inout_detached(
                &Self::nonce(frame),
                &self.aad(frame),
                ciphertext.into(),
                &tag,
            )
            .map_err(|_| FormatError::FrameAuthentication { frame })
    }

    pub(crate) fn shard_mac(&self) -> Result<ShardMac, FormatError> {
        <ShardMac as KeyInit>::new_from_slice(self.mac_key.as_slice())
            .map_err(|_| FormatError::Crypto("HMAC key length"))
    }
}

#[cfg(test)]
mod tests {
    use super::super::layout::Profile;
    use super::*;

    fn identity(version_id: u64, salt: u8) -> VersionIdentity {
        VersionIdentity::new(
            PoolId::from_bytes([3; 16]),
            KeyId::new(1),
            version_id,
            VersionSalt::from_bytes([salt; 32]),
            100,
            Profile::OneTwo,
            16,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    fn sealed(keys: &VersionKeys, frame: u64) -> Vec<u8> {
        let mut buf = vec![7u8; 100];
        let tag = keys
            .seal_frame(frame, &mut buf)
            .unwrap_or_else(|e| panic!("{e}"));
        buf.extend_from_slice(&tag);
        buf
    }

    #[test]
    fn keys_are_never_printed() {
        let key = DataKey::from_bytes([0x5a; 32]);
        assert_eq!(format!("{key:?}"), "DataKey(..)");
        let keys = VersionKeys::derive(&key, &identity(1, 0)).unwrap_or_else(|e| panic!("{e}"));
        let printed = format!("{keys:?}");
        assert!(!printed.contains("cipher") && !printed.contains("mac_key"));
    }

    #[test]
    fn salt_version_and_frame_all_change_the_keystream() {
        // Compare ciphertext bodies without tags: the AAD alone already makes
        // tags differ, so equal bodies would mean a reused key and nonce.
        let key = DataKey::from_bytes([0x5a; 32]);
        let derive =
            |v, s| VersionKeys::derive(&key, &identity(v, s)).unwrap_or_else(|e| panic!("{e}"));
        let body = |keys: &VersionKeys, frame| sealed(keys, frame)[..100].to_vec();
        let base = body(&derive(1, 0), 0);
        assert_eq!(base, body(&derive(1, 0), 0), "deterministic");
        assert_ne!(base, body(&derive(1, 1), 0), "salt");
        assert_ne!(base, body(&derive(2, 0), 0), "version id");
        let keys = derive(1, 0);
        let bodies: Vec<_> = (0..64).map(|frame| body(&keys, frame)).collect();
        for (a, x) in bodies.iter().enumerate() {
            for (b, y) in bodies.iter().enumerate().skip(a + 1) {
                assert_ne!(x, y, "frames {a} and {b} share a keystream");
            }
        }
    }

    #[test]
    fn the_declared_length_is_authenticated() {
        // HKDF does not cover the length, so identical keys result; only the
        // frame AAD stops a frame from being accepted under a different length.
        let key = DataKey::from_bytes([0x5a; 32]);
        let with_len = |len| {
            let id = VersionIdentity::new(
                PoolId::from_bytes([3; 16]),
                KeyId::new(1),
                1,
                VersionSalt::from_bytes([0; 32]),
                len,
                Profile::OneTwo,
                16,
            )
            .unwrap_or_else(|e| panic!("{e}"));
            VersionKeys::derive(&key, &id).unwrap_or_else(|e| panic!("{e}"))
        };
        let frame = sealed(&with_len(100), 0);
        let (body, tag) = frame.split_at(100);
        let mut buf = body.to_vec();
        assert!(with_len(100).open_frame(0, &mut buf, tag).is_ok());
        let mut buf = body.to_vec();
        assert!(matches!(
            with_len(101).open_frame(0, &mut buf, tag),
            Err(FormatError::FrameAuthentication { frame: 0 })
        ));
    }

    #[test]
    fn frames_only_open_at_their_own_position_and_version() {
        let key = DataKey::from_bytes([0x5a; 32]);
        let keys = VersionKeys::derive(&key, &identity(1, 0)).unwrap_or_else(|e| panic!("{e}"));
        let frame = sealed(&keys, 3);
        let (body, tag) = frame.split_at(100);
        let open = |keys: &VersionKeys, index| {
            let mut buf = body.to_vec();
            keys.open_frame(index, &mut buf, tag).map(|()| buf)
        };
        assert_eq!(open(&keys, 3).ok(), Some(vec![7u8; 100]));
        assert!(matches!(
            open(&keys, 2),
            Err(FormatError::FrameAuthentication { frame: 2 })
        ));
        let other = VersionKeys::derive(&key, &identity(2, 0)).unwrap_or_else(|e| panic!("{e}"));
        assert!(open(&other, 3).is_err());
        let wrong_key = VersionKeys::derive(&DataKey::from_bytes([0; 32]), &identity(1, 0))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(open(&wrong_key, 3).is_err());
        let mut short = body.to_vec();
        assert!(keys.open_frame(3, &mut short, &tag[..15]).is_err());
    }
}
