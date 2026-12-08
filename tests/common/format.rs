//! Helpers for storage-format tests: deterministic data, whole-version
//! encode, and decode from in-memory shard objects.

#![allow(dead_code)]

use std::io::Cursor;
use std::ops::Range;

use cloude_pool::storage::format::{
    DataKey, FormatError, KeyId, PoolId, Profile, ShardIndex, VersionIdentity, VersionKeys,
    VersionSalt, decode_stripe_range, encode_stripe, verify_shard_object,
};

pub const KEY: [u8; 32] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
];

/// Parameters of a test version; tweak a field to get a different identity.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub pool: [u8; 16],
    pub key_id: u32,
    pub version: u64,
    pub salt: [u8; 32],
    pub len: u64,
    pub profile: Profile,
    pub fps: u32,
}

impl Params {
    pub fn new(len: u64, profile: Profile, fps: u32) -> Self {
        Self {
            pool: [0x11; 16],
            key_id: 7,
            version: 42,
            salt: [0xa5; 32],
            len,
            profile,
            fps,
        }
    }

    /// Default profile and stripe size for this length, as the pool will choose.
    pub fn default_for(len: u64) -> Self {
        let profile = Profile::for_plaintext_len(len).unwrap();
        Self::new(len, profile, profile.default_frames_per_stripe())
    }

    pub fn identity(&self) -> VersionIdentity {
        VersionIdentity::new(
            PoolId::from_bytes(self.pool),
            KeyId::new(self.key_id),
            self.version,
            VersionSalt::from_bytes(self.salt),
            self.len,
            self.profile,
            self.fps,
        )
        .unwrap()
    }

    pub fn keys(&self) -> VersionKeys {
        self.keys_with(KEY)
    }

    pub fn keys_with(&self, key: [u8; 32]) -> VersionKeys {
        VersionKeys::derive(&DataKey::from_bytes(key), &self.identity()).unwrap()
    }
}

/// Deterministic pseudo-random bytes (xorshift64).
pub fn data(len: u64, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// `objects[stripe][index]` = complete shard object bytes.
pub type Objects = Vec<Vec<Vec<u8>>>;

/// Encodes every stripe, checking that each stripe consumes exactly its
/// plaintext and that sizes match the declared geometry.
pub fn encode_version(keys: &VersionKeys, plaintext: &[u8]) -> Objects {
    let id = keys.identity();
    let n = usize::from(id.profile().total_shards());
    let mut total = 0u64;
    let objects: Objects = (0..id.stripe_count())
        .map(|stripe| {
            let range = id.stripe_plaintext_range(stripe).unwrap();
            let mut input = &plaintext[range.start as usize..];
            let before = input.len();
            let mut shards = vec![Vec::new(); n];
            let encoded = encode_stripe(keys, stripe, &mut input, &mut shards).unwrap();
            assert_eq!(
                (before - input.len()) as u64,
                range.end - range.start,
                "stripe {stripe} read exactly its plaintext"
            );
            let object_len = id.object_len(stripe).unwrap();
            for (i, (shard, summary)) in shards.iter().zip(&encoded).enumerate() {
                assert_eq!(summary.index, ShardIndex::new(i as u8));
                assert_eq!(shard.len() as u64, object_len);
                assert_eq!(summary.object_len, object_len);
                assert_eq!(&shard[shard.len() - 32..], &summary.mac);
                total += object_len;
            }
            shards
        })
        .collect();
    assert_eq!(total, id.host_stored_bytes().unwrap());
    objects
}

/// Decodes a plaintext range of one stripe from the given shard indexes.
pub fn decode(
    keys: &VersionKeys,
    objects: &Objects,
    stripe: u64,
    indexes: &[u8],
    range: Range<u64>,
) -> Result<Vec<u8>, FormatError> {
    let mut sources: Vec<(ShardIndex, Cursor<&[u8]>)> = indexes
        .iter()
        .map(|&i| {
            (
                ShardIndex::new(i),
                // An index the profile lacks gets an empty source; the decoder must
                // reject it before reading.
                Cursor::new(
                    objects[stripe as usize]
                        .get(usize::from(i))
                        .map_or(&[][..], Vec::as_slice),
                ),
            )
        })
        .collect();
    let mut out = Vec::new();
    let written = decode_stripe_range(keys, stripe, &mut sources, range, &mut out)?;
    assert_eq!(written, out.len() as u64);
    Ok(out)
}

/// Decodes a whole stripe from the given indexes.
pub fn decode_stripe(
    keys: &VersionKeys,
    objects: &Objects,
    stripe: u64,
    indexes: &[u8],
) -> Result<Vec<u8>, FormatError> {
    let range = keys.identity().stripe_plaintext_range(stripe).unwrap();
    decode(keys, objects, stripe, indexes, range)
}

/// Decodes the whole version from the given indexes of every stripe.
pub fn decode_version(keys: &VersionKeys, objects: &Objects, indexes: &[u8]) -> Vec<u8> {
    (0..keys.identity().stripe_count())
        .flat_map(|stripe| decode_stripe(keys, objects, stripe, indexes).unwrap())
        .collect()
}

pub fn verify(
    keys: &VersionKeys,
    stripe: u64,
    index: u8,
    object: &[u8],
) -> Result<(), FormatError> {
    verify_shard_object(
        keys,
        stripe,
        ShardIndex::new(index),
        &mut Cursor::new(object),
    )
}

/// All size-`k` subsets of `0..n`, as index lists.
pub fn subsets(n: u8, k: u8) -> Vec<Vec<u8>> {
    (0u32..1 << n)
        .filter(|mask| mask.count_ones() == u32::from(k))
        .map(|mask| (0..n).filter(|i| mask & (1 << i) != 0).collect())
        .collect()
}
