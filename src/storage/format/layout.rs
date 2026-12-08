//! Profiles, version identity, and the byte geometry of frames, stripes,
//! rows, and shard objects. Pure arithmetic; every size the rest of the
//! format writes or expects comes from here.

use std::ops::Range;

use super::FormatError;
use super::header::{HEADER_LEN, TRAILER_LEN};
use super::keys::{KeyId, PoolId, VersionSalt};

/// Plaintext bytes per AEAD frame (the last frame of a version may be shorter).
pub const FRAME_PLAINTEXT_LEN: usize = 64 * 1024;
/// AES-GCM tag length.
pub const TAG_LEN: usize = 16;
/// Stored bytes of a full frame.
pub const FRAME_CIPHERTEXT_LEN: usize = FRAME_PLAINTEXT_LEN + TAG_LEN;
/// Cell length of every full row.
pub const CELL_LEN: usize = 64 * 1024;
/// A short last row's cell length is rounded up to this; the codec's byte
/// layout is stable across its versions only for multiples of 64.
pub const CELL_ALIGN: usize = 64;
/// Versions strictly below this length use the small-file profile.
pub const SMALL_FILE_THRESHOLD: u64 = 1024 * 1024;
/// Upper bound that keeps all geometry arithmetic far from u64 overflow.
pub const MAX_PLAINTEXT_LEN: u64 = 1 << 50;
/// Upper bound on frames per stripe (about 85 MiB per 3+2 shard).
pub const MAX_FRAMES_PER_STRIPE: u32 = 4096;

const FRAME_PLAINTEXT_LEN_U64: u64 = FRAME_PLAINTEXT_LEN as u64;
const FRAME_CIPHERTEXT_LEN_U64: u64 = FRAME_CIPHERTEXT_LEN as u64;
const TAG_LEN_U64: u64 = TAG_LEN as u64;
const CELL_LEN_U64: u64 = CELL_LEN as u64;

/// The fixed erasure layouts. A version's profile never changes after it is
/// written; an undersized host is blocked, never given a narrower profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    /// 1 data + 2 parity, for versions below [`SMALL_FILE_THRESHOLD`].
    OneTwo,
    /// 3 data + 2 parity, for all other non-empty versions.
    ThreeTwo,
}

impl Profile {
    /// Profile for a version of this length; `None` for an empty version,
    /// which has no stripes at all.
    pub fn for_plaintext_len(len: u64) -> Option<Self> {
        match len {
            0 => None,
            len if len < SMALL_FILE_THRESHOLD => Some(Self::OneTwo),
            _ => Some(Self::ThreeTwo),
        }
    }

    pub(crate) fn from_counts(data: u8, parity: u8) -> Option<Self> {
        match (data, parity) {
            (1, 2) => Some(Self::OneTwo),
            (3, 2) => Some(Self::ThreeTwo),
            _ => None,
        }
    }

    /// k: data shards per stripe.
    pub const fn data_shards(self) -> u8 {
        match self {
            Self::OneTwo => 1,
            Self::ThreeTwo => 3,
        }
    }

    /// m: parity shards per stripe.
    pub const fn parity_shards(self) -> u8 {
        2
    }

    /// k + m: distinct accounts a host needs for this profile.
    pub const fn total_shards(self) -> u8 {
        self.data_shards() + self.parity_shards()
    }

    /// Default stripe size: about 32 MiB per 3+2 shard; a whole small file
    /// in one 1+2 stripe.
    pub const fn default_frames_per_stripe(self) -> u32 {
        match self {
            Self::OneTwo => 16,
            Self::ThreeTwo => 1536,
        }
    }

    /// Every shard index of this profile, data indexes first.
    pub fn shard_indexes(self) -> impl Iterator<Item = ShardIndex> {
        (0..self.total_shards()).map(ShardIndex)
    }
}

/// Position of a shard within its stripe: `0..k` data, `k..k+m` parity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShardIndex(u8);

impl ShardIndex {
    pub const fn new(raw: u8) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

/// Everything that identifies a version's encoded bytes. It is persisted
/// with the version and repeated in every shard header; decoding compares
/// headers against the expected identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VersionIdentity {
    pool_id: PoolId,
    key_id: KeyId,
    version_id: u64,
    salt: VersionSalt,
    plaintext_len: u64,
    profile: Profile,
    frames_per_stripe: u32,
}

impl VersionIdentity {
    pub fn new(
        pool_id: PoolId,
        key_id: KeyId,
        version_id: u64,
        salt: VersionSalt,
        plaintext_len: u64,
        profile: Profile,
        frames_per_stripe: u32,
    ) -> Result<Self, FormatError> {
        if plaintext_len == 0 {
            return Err(FormatError::EmptyVersion);
        }
        if plaintext_len > MAX_PLAINTEXT_LEN {
            return Err(FormatError::PlaintextTooLarge(plaintext_len));
        }
        if !(1..=MAX_FRAMES_PER_STRIPE).contains(&frames_per_stripe) {
            return Err(FormatError::InvalidFramesPerStripe(frames_per_stripe));
        }
        Ok(Self {
            pool_id,
            key_id,
            version_id,
            salt,
            plaintext_len,
            profile,
            frames_per_stripe,
        })
    }

    pub fn pool_id(&self) -> PoolId {
        self.pool_id
    }

    pub fn key_id(&self) -> KeyId {
        self.key_id
    }

    pub fn version_id(&self) -> u64 {
        self.version_id
    }

    pub fn salt(&self) -> VersionSalt {
        self.salt
    }

    pub fn plaintext_len(&self) -> u64 {
        self.plaintext_len
    }

    pub fn profile(&self) -> Profile {
        self.profile
    }

    pub fn frames_per_stripe(&self) -> u32 {
        self.frames_per_stripe
    }

    pub fn frame_count(&self) -> u64 {
        self.plaintext_len.div_ceil(FRAME_PLAINTEXT_LEN_U64)
    }

    pub fn stripe_count(&self) -> u64 {
        self.frame_count()
            .div_ceil(u64::from(self.frames_per_stripe))
    }

    fn check_stripe(&self, stripe: u64) -> Result<(), FormatError> {
        let count = self.stripe_count();
        if stripe < count {
            Ok(())
        } else {
            Err(FormatError::NoSuchStripe { stripe, count })
        }
    }

    /// Global frame indexes held by a stripe.
    pub fn stripe_frames(&self, stripe: u64) -> Result<Range<u64>, FormatError> {
        self.check_stripe(stripe)?;
        let per = u64::from(self.frames_per_stripe);
        let start = stripe * per;
        Ok(start..(start + per).min(self.frame_count()))
    }

    /// Version plaintext offsets covered by a stripe.
    pub fn stripe_plaintext_range(&self, stripe: u64) -> Result<Range<u64>, FormatError> {
        let frames = self.stripe_frames(stripe)?;
        Ok(frames.start * FRAME_PLAINTEXT_LEN_U64
            ..(frames.end * FRAME_PLAINTEXT_LEN_U64).min(self.plaintext_len))
    }

    /// Stripe containing a plaintext offset (which must be below the length).
    pub fn stripe_of_offset(&self, offset: u64) -> Result<u64, FormatError> {
        let stripe = offset / FRAME_PLAINTEXT_LEN_U64 / u64::from(self.frames_per_stripe);
        self.check_stripe(stripe)?;
        Ok(stripe)
    }

    /// Plaintext length of a frame that exists.
    pub(crate) fn frame_plaintext_len(&self, frame: u64) -> usize {
        let remaining = self
            .plaintext_len
            .saturating_sub(frame * FRAME_PLAINTEXT_LEN_U64);
        // Bounded by FRAME_PLAINTEXT_LEN, so it fits in usize.
        remaining.min(FRAME_PLAINTEXT_LEN_U64) as usize
    }

    pub fn stripe_geometry(&self, stripe: u64) -> Result<StripeGeometry, FormatError> {
        let frames = self.stripe_frames(stripe)?;
        let plain = self.stripe_plaintext_range(stripe)?;
        let cipher_len = (plain.end - plain.start) + TAG_LEN_U64 * (frames.end - frames.start);
        let k = u64::from(self.profile.data_shards());
        let row_len = k * CELL_LEN_U64;
        let full_rows = cipher_len / row_len;
        let remainder = cipher_len % row_len;
        // At most CELL_LEN because remainder < k * CELL_LEN and CELL_LEN is a
        // multiple of CELL_ALIGN.
        let last_cell_len = remainder.div_ceil(k).next_multiple_of(CELL_ALIGN as u64) as usize;
        Ok(StripeGeometry {
            data_shards: self.profile.data_shards(),
            cipher_len,
            full_rows,
            last_cell_len,
        })
    }

    /// The rows (first and last, inclusive) that hold every frame touching
    /// the non-empty plaintext `range` of `stripe`: exactly the rows
    /// [`decode_stripe_range`](super::decode_stripe_range) reads for it.
    pub fn rows_for_range(
        &self,
        stripe: u64,
        range: &Range<u64>,
    ) -> Result<(u64, u64), FormatError> {
        let plain = self.stripe_plaintext_range(stripe)?;
        if range.is_empty() || range.start < plain.start || range.end > plain.end {
            return Err(FormatError::RangeOutsideStripe {
                stripe,
                start: range.start,
                end: range.end,
            });
        }
        let geometry = self.stripe_geometry(stripe)?;
        let frame_of = |offset: u64| (offset - plain.start) / FRAME_PLAINTEXT_LEN_U64;
        let cipher_start = frame_cipher_offset(frame_of(range.start));
        let cipher_end =
            frame_cipher_offset(frame_of(range.end - 1) + 1).min(geometry.cipher_len());
        Ok((
            geometry.row_of(cipher_start),
            geometry.row_of(cipher_end - 1),
        ))
    }

    /// Stored bytes of one shard object of a stripe, including header and
    /// trailer: the size a backend must accept for it.
    pub fn object_len(&self, stripe: u64) -> Result<u64, FormatError> {
        Ok(self.stripe_geometry(stripe)?.object_len())
    }

    /// Stored bytes of all k+m shard objects of every stripe: what one
    /// complete host copy of this version occupies.
    pub fn host_stored_bytes(&self) -> Result<u64, FormatError> {
        let count = self.stripe_count();
        let shards = u64::from(self.profile.total_shards());
        // All stripes but the last share one geometry.
        Ok(shards * ((count - 1) * self.object_len(0)? + self.object_len(count - 1)?))
    }
}

/// Byte layout of one stripe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripeGeometry {
    data_shards: u8,
    cipher_len: u64,
    full_rows: u64,
    last_cell_len: usize,
}

impl StripeGeometry {
    /// Ciphertext bytes (frames plus tags) in the stripe.
    pub fn cipher_len(&self) -> u64 {
        self.cipher_len
    }

    /// Rows of [`CELL_LEN`] cells.
    pub fn full_rows(&self) -> u64 {
        self.full_rows
    }

    /// Cell length of the short last row, or 0 when every row is full.
    pub fn last_cell_len(&self) -> usize {
        self.last_cell_len
    }

    pub fn rows(&self) -> u64 {
        self.full_rows + u64::from(self.last_cell_len > 0)
    }

    pub fn cell_len(&self, row: u64) -> usize {
        if row < self.full_rows {
            CELL_LEN
        } else {
            self.last_cell_len
        }
    }

    /// Ciphertext bytes held by a row (the last row's cells may be padded).
    pub(crate) fn row_cipher_range(&self, row: u64) -> Range<u64> {
        let full_row = u64::from(self.data_shards) * CELL_LEN_U64;
        let start = row * full_row;
        start..(start + full_row).min(self.cipher_len)
    }

    /// Row holding a ciphertext offset within the stripe.
    pub(crate) fn row_of(&self, cipher_offset: u64) -> u64 {
        cipher_offset / (u64::from(self.data_shards) * CELL_LEN_U64)
    }

    /// Offsets within a shard object of the cells of rows `first..=last`.
    /// Every row before the last is full, so row `r` starts at
    /// `HEADER_LEN + r * CELL_LEN`.
    pub fn rows_object_range(&self, first: u64, last: u64) -> Range<u64> {
        let header = HEADER_LEN as u64;
        header + first * CELL_LEN_U64..header + last * CELL_LEN_U64 + self.cell_len(last) as u64
    }

    /// Payload bytes of each shard object (every shard has the same length).
    pub fn payload_len(&self) -> u64 {
        self.full_rows * CELL_LEN_U64 + self.last_cell_len as u64
    }

    pub fn object_len(&self) -> u64 {
        (HEADER_LEN + TRAILER_LEN) as u64 + self.payload_len()
    }
}

/// Ciphertext offset of a stripe-local frame.
pub(crate) fn frame_cipher_offset(local_frame: u64) -> u64 {
    local_frame * FRAME_CIPHERTEXT_LEN_U64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(len: u64, profile: Profile, fps: u32) -> VersionIdentity {
        VersionIdentity::new(
            PoolId::from_bytes([1; 16]),
            KeyId::new(1),
            9,
            VersionSalt::from_bytes([2; 32]),
            len,
            profile,
            fps,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn profile_follows_the_small_file_threshold() {
        assert_eq!(Profile::for_plaintext_len(0), None);
        assert_eq!(Profile::for_plaintext_len(1), Some(Profile::OneTwo));
        assert_eq!(
            Profile::for_plaintext_len(SMALL_FILE_THRESHOLD - 1),
            Some(Profile::OneTwo)
        );
        assert_eq!(
            Profile::for_plaintext_len(SMALL_FILE_THRESHOLD),
            Some(Profile::ThreeTwo)
        );
        assert_eq!(Profile::OneTwo.total_shards(), 3);
        assert_eq!(Profile::ThreeTwo.total_shards(), 5);
        assert_eq!(Profile::from_counts(2, 2), None);
    }

    #[test]
    fn identity_rejects_invalid_parameters() {
        let make = |len, fps| {
            VersionIdentity::new(
                PoolId::from_bytes([0; 16]),
                KeyId::new(0),
                1,
                VersionSalt::from_bytes([0; 32]),
                len,
                Profile::ThreeTwo,
                fps,
            )
        };
        assert!(matches!(make(0, 1), Err(FormatError::EmptyVersion)));
        assert!(matches!(
            make(MAX_PLAINTEXT_LEN + 1, 1),
            Err(FormatError::PlaintextTooLarge(_))
        ));
        assert!(matches!(
            make(1, 0),
            Err(FormatError::InvalidFramesPerStripe(0))
        ));
        assert!(matches!(
            make(1, MAX_FRAMES_PER_STRIPE + 1),
            Err(FormatError::InvalidFramesPerStripe(_))
        ));
        assert!(make(MAX_PLAINTEXT_LEN, MAX_FRAMES_PER_STRIPE).is_ok());
    }

    #[test]
    fn default_three_two_stripe_is_about_32_mib_per_shard() {
        // 1536 frames: 100_687_872 ciphertext bytes = 512 full rows plus a
        // 24_576-byte remainder, which becomes an 8_192-byte last cell.
        let id = identity(10 * 1536 * 65536, Profile::ThreeTwo, 1536);
        let g = id.stripe_geometry(0).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(g.cipher_len(), 100_687_872);
        assert_eq!(g.full_rows(), 512);
        assert_eq!(g.last_cell_len(), 8192);
        assert_eq!(g.payload_len(), 33_562_624);
        assert_eq!(g.object_len(), 33_562_624 + 144);
        assert_eq!(id.stripe_count(), 10);
        assert_eq!(
            id.host_stored_bytes().ok(),
            Some(5 * 10 * (33_562_624 + 144))
        );
    }

    #[test]
    fn short_versions_and_last_stripes() {
        // One byte: one frame of 17 ciphertext bytes; k=1 cell rounds to 64.
        let id = identity(1, Profile::OneTwo, 16);
        let g = id.stripe_geometry(0).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            (g.cipher_len(), g.full_rows(), g.last_cell_len()),
            (17, 0, 64)
        );
        assert_eq!(g.rows(), 1);
        assert_eq!(id.host_stored_bytes().ok(), Some(3 * (64 + 144)));

        // Three frames plus 10 bytes in stripes of two frames, 3+2.
        let len = 3 * 65536 + 10;
        let id = identity(len, Profile::ThreeTwo, 2);
        assert_eq!(id.frame_count(), 4);
        assert_eq!(id.stripe_count(), 2);
        assert_eq!(id.stripe_frames(1).ok(), Some(2..4));
        assert_eq!(id.stripe_plaintext_range(1).ok(), Some(131_072..len));
        let last = id.stripe_geometry(1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(last.cipher_len(), 65536 + 10 + 32);
        // 65578 bytes over 3 cells: ceil = 21860, aligned to 21888.
        assert_eq!(last.last_cell_len(), 21888);
        assert_eq!(id.stripe_of_offset(len - 1).ok(), Some(1));
        assert!(matches!(
            id.stripe_of_offset(len + 65536 * 2),
            Err(FormatError::NoSuchStripe { .. })
        ));
        assert!(matches!(
            id.stripe_geometry(2),
            Err(FormatError::NoSuchStripe {
                stripe: 2,
                count: 2
            })
        ));
    }

    #[test]
    fn rows_for_a_range_cover_its_frames_only() {
        // 3+2, four frames per stripe: 262_208 ciphertext bytes, rows of
        // 196_608, so frames 0-2 start in row 0 and frame 3 in row 1.
        let id = identity(10 * 65536, Profile::ThreeTwo, 4);
        let g = id.stripe_geometry(0).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(g.rows(), 2);
        let rows = |r: Range<u64>| id.rows_for_range(0, &r).ok();
        assert_eq!(rows(0..1), Some((0, 0)));
        assert_eq!(rows(65536..2 * 65536), Some((0, 0)));
        // Frame 2 spans 131_104..196_656, past row 0's 196_608 bytes.
        assert_eq!(rows(2 * 65536..2 * 65536 + 1), Some((0, 1)));
        assert_eq!(rows(3 * 65536..4 * 65536), Some((1, 1)));
        assert_eq!(rows(0..4 * 65536), Some((0, 1)));
        // Stripe 1 starts again at row 0.
        assert_eq!(
            id.rows_for_range(1, &(4 * 65536..4 * 65536 + 5)).ok(),
            Some((0, 0))
        );
        for bad in [0..0, 4 * 65536 - 1..4 * 65536 + 1] {
            assert!(matches!(
                id.rows_for_range(0, &bad),
                Err(FormatError::RangeOutsideStripe { .. })
            ));
        }
        let header = HEADER_LEN as u64;
        assert_eq!(g.rows_object_range(0, 0), header..header + 65536);
        assert_eq!(
            g.rows_object_range(0, 1),
            header..header + 65536 + g.last_cell_len() as u64
        );
        assert_eq!(
            g.rows_object_range(0, 1).end,
            g.object_len() - TRAILER_LEN as u64
        );
    }

    #[test]
    fn exact_full_rows_have_no_last_cell() {
        // 3 cells of ciphertext exactly: 196_608 bytes = 3 frames' worth
        // minus tags is not frame aligned, so construct via the 1+2 profile:
        // one frame of 65_520 bytes gives exactly 65_536 ciphertext bytes.
        let id = identity(65_520, Profile::OneTwo, 16);
        let g = id.stripe_geometry(0).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((g.full_rows(), g.last_cell_len(), g.rows()), (1, 0, 1));
        assert_eq!(g.cell_len(0), CELL_LEN);
        assert_eq!(g.payload_len(), 65_536);
    }
}
