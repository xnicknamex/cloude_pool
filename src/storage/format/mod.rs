//! Storage format v1 (ADR 0004): AES-256-GCM frames, Reed-Solomon stripes,
//! and self-describing shard objects.
//!
//! A non-empty file version's plaintext is split into 64 KiB frames, each
//! sealed with a per-version key and a frame-index nonce. The ciphertext
//! stream is cut into stripes of whole frames; each stripe is laid out in rows
//! of `k` cells and every row is Reed-Solomon encoded into `m` parity cells.
//! Shard `i` of a stripe is one object: a fixed header, cell `i` of every row,
//! and an HMAC-SHA256 trailer. Every host stores identical shard objects.
//!
//! Everything here is synchronous CPU and caller-supplied I/O with bounded
//! buffers (a few rows of cells). Callers run it on a blocking worker, never
//! on an async network worker, and own flushing, fsync, and publication.
//! Empty versions have no stripes and never reach this module.

mod header;
mod keys;
mod layout;
mod stripe;

pub use header::{HEADER_LEN, ShardHeader, TRAILER_LEN};
pub(crate) use keys::hex;
pub use keys::{DataKey, KeyId, PoolId, VersionKeys, VersionSalt};
pub use layout::{
    CELL_ALIGN, CELL_LEN, FRAME_CIPHERTEXT_LEN, FRAME_PLAINTEXT_LEN, MAX_FRAMES_PER_STRIPE,
    MAX_PLAINTEXT_LEN, Profile, SMALL_FILE_THRESHOLD, ShardIndex, StripeGeometry, TAG_LEN,
    VersionIdentity,
};
pub use stripe::{EncodedShard, decode_stripe_range, encode_stripe, verify_shard_object};

/// Format version written into every shard header and frame AAD.
pub const FORMAT_VERSION: u16 = 1;

/// Rejections and failures of the format layer. Integrity variants name the
/// shard index or frame so callers can count verified distinct indexes and
/// retry with other copies.
#[derive(Debug, thiserror::Error)]
pub enum FormatError {
    #[error("an empty version has no stripes")]
    EmptyVersion,
    #[error("plaintext length {0} exceeds the format limit of {MAX_PLAINTEXT_LEN} bytes")]
    PlaintextTooLarge(u64),
    #[error("frames per stripe must be between 1 and {max}, got {0}", max = MAX_FRAMES_PER_STRIPE)]
    InvalidFramesPerStripe(u32),
    #[error("stripe {stripe} does not exist; the version has {count} stripes")]
    NoSuchStripe { stripe: u64, count: u64 },
    #[error("shard index {0} does not exist in this profile")]
    NoSuchShardIndex(u8),
    #[error("expected {expected} shard writers, got {got}")]
    WrongShardCount { expected: usize, got: usize },
    #[error("plaintext range {start}..{end} is not within stripe {stripe}")]
    RangeOutsideStripe { stripe: u64, start: u64, end: u64 },
    #[error("plaintext ended after {got} of {expected} bytes")]
    ShortPlaintext { expected: u64, got: u64 },
    #[error("invalid shard header: {0}")]
    InvalidHeader(&'static str),
    #[error("unsupported storage format version {0}")]
    UnsupportedFormatVersion(u16),
    #[error("shard {index} belongs to a different pool, version, stripe, or index")]
    IdentityMismatch { index: u8 },
    #[error("shard index {0} was supplied more than once")]
    DuplicateIndex(u8),
    #[error("need {needed} distinct shard indexes, have {available}")]
    NotEnoughShards { needed: u8, available: usize },
    #[error("shard {index} is shorter than its stripe requires")]
    Truncated { index: u8 },
    #[error("shard {index} has bytes after its trailer")]
    TrailingBytes { index: u8 },
    #[error("shard {index} failed its integrity check")]
    ShardIntegrity { index: u8 },
    #[error("frame {frame} failed authentication")]
    FrameAuthentication { frame: u64 },
    #[error("stripe padding is not zero")]
    NonZeroPadding,
    #[error("erasure codec: {0}")]
    Codec(#[from] reed_solomon_simd::Error),
    #[error("cryptographic operation failed: {0}")]
    Crypto(&'static str),
    #[error("format invariant violated: {0}")]
    Internal(&'static str),
    #[error("shard I/O: {0}")]
    Io(#[source] std::io::Error),
}
