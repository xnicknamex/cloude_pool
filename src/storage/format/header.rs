//! Fixed 112-byte shard header (big-endian). A shard object is
//! `header || payload || HMAC-SHA256(header || payload)`.
//!
//! ```text
//! 0   8  magic "CLPSHARD"        76  8  plaintext length
//! 8   2  format version (1)      84  4  frame plaintext length (65536)
//! 10  1  cipher (1 = AES-256-GCM)  88  4  cell length (65536)
//! 11  1  codec (1, see CODEC_*)  92  4  frames per stripe
//! 12  1  k   13 1 m   14 1 index 96  8  stripe index
//! 15  1  reserved (0)            104 8  stripe count
//! 16  4  key id
//! 20 16  pool id
//! 36  8  version id
//! 44 32  version salt
//! ```

use super::keys::{CIPHER_AES_256_GCM, KeyId, PoolId, VersionSalt};
use super::layout::{CELL_LEN, FRAME_PLAINTEXT_LEN, Profile, ShardIndex, VersionIdentity};
use super::{FORMAT_VERSION, FormatError};

pub const HEADER_LEN: usize = 112;
/// HMAC-SHA256 tag after the payload.
pub const TRAILER_LEN: usize = 32;

const MAGIC: &[u8; 8] = b"CLPSHARD";
/// reed-solomon-simd 3.x (Leopard-style GF(2^16) systematic code), each row
/// encoded independently with cell lengths that are multiples of 64 bytes.
pub(crate) const CODEC_RS_LEOPARD_GF16: u8 = 1;

/// Decoded header of one shard object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShardHeader {
    pub identity: VersionIdentity,
    pub stripe: u64,
    pub index: ShardIndex,
}

fn u16_at(b: &[u8; HEADER_LEN], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8; HEADER_LEN], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8; HEADER_LEN], at: usize) -> u64 {
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&b[at..at + 8]);
    u64::from_be_bytes(raw)
}

impl ShardHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let id = &self.identity;
        let profile = id.profile();
        let mut b = [0u8; HEADER_LEN];
        b[0..8].copy_from_slice(MAGIC);
        b[8..10].copy_from_slice(&FORMAT_VERSION.to_be_bytes());
        b[10] = CIPHER_AES_256_GCM;
        b[11] = CODEC_RS_LEOPARD_GF16;
        b[12] = profile.data_shards();
        b[13] = profile.parity_shards();
        b[14] = self.index.get();
        b[16..20].copy_from_slice(&id.key_id().get().to_be_bytes());
        b[20..36].copy_from_slice(id.pool_id().as_bytes());
        b[36..44].copy_from_slice(&id.version_id().to_be_bytes());
        b[44..76].copy_from_slice(id.salt().as_bytes());
        b[76..84].copy_from_slice(&id.plaintext_len().to_be_bytes());
        b[84..88].copy_from_slice(&(FRAME_PLAINTEXT_LEN as u32).to_be_bytes());
        b[88..92].copy_from_slice(&(CELL_LEN as u32).to_be_bytes());
        b[92..96].copy_from_slice(&id.frames_per_stripe().to_be_bytes());
        b[96..104].copy_from_slice(&self.stripe.to_be_bytes());
        b[104..112].copy_from_slice(&id.stripe_count().to_be_bytes());
        b
    }

    /// Parses and checks internal consistency. Whether the shard belongs to
    /// the expected version is the caller's comparison; authenticity needs
    /// the trailer MAC or successful frame authentication.
    pub fn parse(b: &[u8; HEADER_LEN]) -> Result<Self, FormatError> {
        if &b[0..8] != MAGIC {
            return Err(FormatError::InvalidHeader("bad magic"));
        }
        let version = u16_at(b, 8);
        if version != FORMAT_VERSION {
            return Err(FormatError::UnsupportedFormatVersion(version));
        }
        if b[10] != CIPHER_AES_256_GCM {
            return Err(FormatError::InvalidHeader("unknown cipher"));
        }
        if b[11] != CODEC_RS_LEOPARD_GF16 {
            return Err(FormatError::InvalidHeader("unknown codec"));
        }
        let profile = Profile::from_counts(b[12], b[13])
            .ok_or(FormatError::InvalidHeader("unsupported k+m profile"))?;
        if b[14] >= profile.total_shards() {
            return Err(FormatError::InvalidHeader("shard index out of range"));
        }
        if b[15] != 0 {
            return Err(FormatError::InvalidHeader("reserved byte set"));
        }
        if u32_at(b, 84) != FRAME_PLAINTEXT_LEN as u32 {
            return Err(FormatError::InvalidHeader("unsupported frame length"));
        }
        if u32_at(b, 88) != CELL_LEN as u32 {
            return Err(FormatError::InvalidHeader("unsupported cell length"));
        }
        let mut pool = [0u8; 16];
        pool.copy_from_slice(&b[20..36]);
        let mut salt = [0u8; 32];
        salt.copy_from_slice(&b[44..76]);
        let identity = VersionIdentity::new(
            PoolId::from_bytes(pool),
            KeyId::new(u32_at(b, 16)),
            u64_at(b, 36),
            VersionSalt::from_bytes(salt),
            u64_at(b, 76),
            profile,
            u32_at(b, 92),
        )
        .map_err(|_| FormatError::InvalidHeader("invalid version parameters"))?;
        let stripe = u64_at(b, 96);
        if u64_at(b, 104) != identity.stripe_count() || stripe >= identity.stripe_count() {
            return Err(FormatError::InvalidHeader("inconsistent stripe count"));
        }
        Ok(Self {
            identity,
            stripe,
            index: ShardIndex::new(b[14]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> ShardHeader {
        let identity = VersionIdentity::new(
            PoolId::from_bytes([0xab; 16]),
            KeyId::new(0x0102_0304),
            0x1122_3344_5566_7788,
            VersionSalt::from_bytes([0xcd; 32]),
            5 * 65536 + 3,
            Profile::ThreeTwo,
            2,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        ShardHeader {
            identity,
            stripe: 2,
            index: ShardIndex::new(4),
        }
    }

    #[test]
    fn round_trips_with_a_pinned_layout() {
        let h = header();
        let b = h.encode();
        assert_eq!(&b[0..16], b"CLPSHARD\x00\x01\x01\x01\x03\x02\x04\x00");
        assert_eq!(&b[16..20], &[1, 2, 3, 4]);
        assert_eq!(
            &b[36..44],
            &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
        );
        assert_eq!(u64_at(&b, 76), 5 * 65536 + 3);
        assert_eq!(u32_at(&b, 92), 2);
        assert_eq!((u64_at(&b, 96), u64_at(&b, 104)), (2, 3));
        assert_eq!(ShardHeader::parse(&b).ok(), Some(h));
    }

    #[test]
    fn rejects_inconsistent_or_unsupported_headers() {
        let good = header().encode();
        let cases: [(usize, u8); 12] = [
            (0, b'X'), // magic
            (9, 2),    // format version
            (10, 2),   // cipher
            (11, 9),   // codec
            (12, 2),   // k (2+2 is not a profile)
            (14, 5),   // index >= k+m
            (15, 1),   // reserved
            (86, 1),   // frame length
            (90, 1),   // cell length
            (95, 0),   // frames per stripe = 0
            (103, 3),  // stripe index = count
            (111, 9),  // stripe count disagrees
        ];
        for (at, value) in cases {
            let mut b = good;
            b[at] = value;
            assert!(ShardHeader::parse(&b).is_err(), "byte {at} = {value}");
        }
        let mut b = good;
        b[9] = 2;
        assert!(matches!(
            ShardHeader::parse(&b),
            Err(FormatError::UnsupportedFormatVersion(2))
        ));
        let mut b = good;
        b[76..84].copy_from_slice(&0u64.to_be_bytes());
        assert!(ShardHeader::parse(&b).is_err(), "zero plaintext length");
    }
}
