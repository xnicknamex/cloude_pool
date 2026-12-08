//! Streaming stripe encode, ranged decode, and whole-object verification.
//!
//! Memory per call is a few rows of cells plus one frame, independent of the
//! stripe size: about `(2k + m) * CELL_LEN + FRAME_CIPHERTEXT_LEN` bytes.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;

use hmac::Mac;
use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};

use super::FormatError;
use super::header::{HEADER_LEN, ShardHeader, TRAILER_LEN};
use super::keys::{ShardMac, VersionKeys};
use super::layout::{
    CELL_LEN, FRAME_CIPHERTEXT_LEN, FRAME_PLAINTEXT_LEN, ShardIndex, StripeGeometry, TAG_LEN,
    frame_cipher_offset,
};

/// Result of encoding one shard object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedShard {
    pub index: ShardIndex,
    /// Bytes written: header, payload, and trailer.
    pub object_len: u64,
    /// The trailer MAC, usable as the object's integrity reference.
    pub mac: [u8; TRAILER_LEN],
}

fn write_err(e: io::Error) -> FormatError {
    FormatError::Io(e)
}

fn read_err(index: ShardIndex) -> impl Fn(io::Error) -> FormatError {
    move |e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            FormatError::Truncated { index: index.get() }
        } else {
            FormatError::Io(e)
        }
    }
}

/// Encodes stripe `stripe` of the version that `keys` belongs to.
///
/// Reads exactly the stripe's plaintext from `plaintext` (no more) and writes
/// one complete shard object to each writer: `shards[i]` receives index `i`,
/// so `shards.len()` must be k+m. Encoding is deterministic: the same key,
/// identity, and plaintext always produce the same bytes.
pub fn encode_stripe<R: Read, W: Write>(
    keys: &VersionKeys,
    stripe: u64,
    plaintext: &mut R,
    shards: &mut [W],
) -> Result<Vec<EncodedShard>, FormatError> {
    let id = *keys.identity();
    let profile = id.profile();
    let (k, m) = (
        usize::from(profile.data_shards()),
        usize::from(profile.parity_shards()),
    );
    if shards.len() != k + m {
        return Err(FormatError::WrongShardCount {
            expected: k + m,
            got: shards.len(),
        });
    }
    let geometry = id.stripe_geometry(stripe)?;
    let frames = id.stripe_frames(stripe)?;

    let mut macs = Vec::with_capacity(k + m);
    for (index, shard) in profile.shard_indexes().zip(shards.iter_mut()) {
        let header = ShardHeader {
            identity: id,
            stripe,
            index,
        }
        .encode();
        shard.write_all(&header).map_err(write_err)?;
        let mut mac = keys.shard_mac()?;
        mac.update(&header);
        macs.push(mac);
    }

    let mut rows = RowWriter {
        geometry,
        k,
        m,
        encoder: None,
        row: 0,
        buf: vec![0u8; k * CELL_LEN],
        filled: 0,
    };
    let mut frame_buf = vec![0u8; FRAME_CIPHERTEXT_LEN];
    let expected = id.stripe_plaintext_range(stripe)?;
    let mut consumed = 0u64;
    for frame in frames {
        let len = id.frame_plaintext_len(frame);
        let body = &mut frame_buf[..len];
        read_full(plaintext, body).map_err(|e| match e {
            ReadFull::Short(got) => FormatError::ShortPlaintext {
                expected: expected.end - expected.start,
                got: consumed + got as u64,
            },
            ReadFull::Io(e) => FormatError::Io(e),
        })?;
        consumed += len as u64;
        let tag = keys.seal_frame(frame, body)?;
        frame_buf[len..len + TAG_LEN].copy_from_slice(&tag);
        rows.push(&frame_buf[..len + TAG_LEN], shards, &mut macs)?;
    }
    rows.finish(shards, &mut macs)?;

    let object_len = geometry.object_len();
    let mut out = Vec::with_capacity(k + m);
    for ((index, shard), mac) in profile.shard_indexes().zip(shards.iter_mut()).zip(macs) {
        let mut tag = [0u8; TRAILER_LEN];
        tag.copy_from_slice(mac.finalize().into_bytes().as_slice());
        shard.write_all(&tag).map_err(write_err)?;
        out.push(EncodedShard {
            index,
            object_len,
            mac: tag,
        });
    }
    Ok(out)
}

enum ReadFull {
    Short(usize),
    Io(io::Error),
}

/// Fills `buf` completely, reporting how much arrived if the reader ends.
fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<(), ReadFull> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Err(ReadFull::Short(filled)),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(ReadFull::Io(e)),
        }
    }
    Ok(())
}

/// Accumulates stripe ciphertext into rows and writes each row's data and
/// parity cells to the shard writers.
struct RowWriter {
    geometry: StripeGeometry,
    k: usize,
    m: usize,
    encoder: Option<ReedSolomonEncoder>,
    row: u64,
    buf: Vec<u8>,
    filled: usize,
}

impl RowWriter {
    fn push<W: Write>(
        &mut self,
        mut bytes: &[u8],
        shards: &mut [W],
        macs: &mut [ShardMac],
    ) -> Result<(), FormatError> {
        while !bytes.is_empty() {
            let row_len = self.k * self.geometry.cell_len(self.row);
            if row_len == 0 {
                return Err(FormatError::Internal("ciphertext exceeds stripe geometry"));
            }
            let take = bytes.len().min(row_len - self.filled);
            self.buf[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
            self.filled += take;
            bytes = &bytes[take..];
            if self.filled == row_len {
                self.emit(shards, macs)?;
            }
        }
        Ok(())
    }

    fn finish<W: Write>(
        &mut self,
        shards: &mut [W],
        macs: &mut [ShardMac],
    ) -> Result<(), FormatError> {
        if self.filled > 0 {
            // Short last row: zero padding up to k aligned cells.
            let row_len = self.k * self.geometry.cell_len(self.row);
            self.buf[self.filled..row_len].fill(0);
            self.emit(shards, macs)?;
        }
        if self.row != self.geometry.rows() {
            return Err(FormatError::Internal(
                "ciphertext does not fill stripe geometry",
            ));
        }
        Ok(())
    }

    fn emit<W: Write>(
        &mut self,
        shards: &mut [W],
        macs: &mut [ShardMac],
    ) -> Result<(), FormatError> {
        let cell = self.geometry.cell_len(self.row);
        let data = &self.buf[..self.k * cell];
        for (i, chunk) in data.chunks_exact(cell).enumerate() {
            shards[i].write_all(chunk).map_err(write_err)?;
            macs[i].update(chunk);
        }
        let encoder = match &mut self.encoder {
            Some(encoder) => {
                encoder.reset(self.k, self.m, cell)?;
                encoder
            }
            empty => empty.insert(ReedSolomonEncoder::new(self.k, self.m, cell)?),
        };
        for chunk in data.chunks_exact(cell) {
            encoder.add_original_shard(chunk)?;
        }
        let parity = encoder.encode()?;
        for (j, cell_bytes) in parity.recovery_iter().enumerate() {
            shards[self.k + j]
                .write_all(cell_bytes)
                .map_err(write_err)?;
            macs[self.k + j].update(cell_bytes);
        }
        self.row += 1;
        self.filled = 0;
        Ok(())
    }
}

/// Picks k distinct sources, data indexes first, after rejecting unknown and
/// duplicate indexes. Returns positions into `sources`.
fn choose_sources<R>(
    total: u8,
    k: u8,
    sources: &[(ShardIndex, R)],
) -> Result<Vec<usize>, FormatError> {
    let mut seen = vec![false; usize::from(total)];
    for (index, _) in sources {
        let raw = index.get();
        let slot = seen
            .get_mut(usize::from(raw))
            .ok_or(FormatError::NoSuchShardIndex(raw))?;
        if *slot {
            return Err(FormatError::DuplicateIndex(raw));
        }
        *slot = true;
    }
    if sources.len() < usize::from(k) {
        return Err(FormatError::NotEnoughShards {
            needed: k,
            available: sources.len(),
        });
    }
    let mut order: Vec<usize> = (0..sources.len()).collect();
    order.sort_by_key(|&pos| sources[pos].0);
    order.truncate(usize::from(k));
    Ok(order)
}

fn read_header<R: Read>(index: ShardIndex, reader: &mut R) -> Result<ShardHeader, FormatError> {
    let mut raw = [0u8; HEADER_LEN];
    reader.read_exact(&mut raw).map_err(read_err(index))?;
    ShardHeader::parse(&raw)
}

fn check_header(
    keys: &VersionKeys,
    stripe: u64,
    index: ShardIndex,
    header: &ShardHeader,
) -> Result<(), FormatError> {
    let expected = ShardHeader {
        identity: *keys.identity(),
        stripe,
        index,
    };
    if *header == expected {
        Ok(())
    } else {
        Err(FormatError::IdentityMismatch { index: index.get() })
    }
}

/// Decodes plaintext bytes `range` (version offsets, within stripe `stripe`)
/// from any k distinct shard indexes and writes them to `out`.
///
/// Every frame is authenticated before any of its plaintext is written, so a
/// failure leaves `out` holding only verified bytes of earlier frames. Headers
/// of the sources actually used must match the expected identity. Data
/// indexes are preferred, so a healthy stripe needs no reconstruction. The
/// trailer MAC is not checked here (a range read does not see the whole
/// object); use [`verify_shard_object`] to attribute a failure to a shard.
/// Returns the number of bytes written.
pub fn decode_stripe_range<R: Read + Seek, W: Write>(
    keys: &VersionKeys,
    stripe: u64,
    sources: &mut [(ShardIndex, R)],
    range: Range<u64>,
    out: &mut W,
) -> Result<u64, FormatError> {
    let id = *keys.identity();
    let profile = id.profile();
    let stripe_plain = id.stripe_plaintext_range(stripe)?;
    if range.start > range.end || range.start < stripe_plain.start || range.end > stripe_plain.end {
        return Err(FormatError::RangeOutsideStripe {
            stripe,
            start: range.start,
            end: range.end,
        });
    }
    let chosen = choose_sources(profile.total_shards(), profile.data_shards(), sources)?;
    if range.is_empty() {
        return Ok(0);
    }
    let geometry = id.stripe_geometry(stripe)?;
    let k = usize::from(profile.data_shards());
    let m = usize::from(profile.parity_shards());

    // Stripe-local frames and the ciphertext they occupy.
    let first_frame = id.stripe_frames(stripe)?.start;
    let frame_of = |offset: u64| (offset - stripe_plain.start) / FRAME_PLAINTEXT_LEN as u64;
    let (local_first, local_last) = (frame_of(range.start), frame_of(range.end - 1));
    let cipher_end = frame_cipher_offset(local_last + 1).min(geometry.cipher_len());
    let first_row = geometry.row_of(frame_cipher_offset(local_first));
    let last_row = geometry.row_of(cipher_end - 1);

    for &pos in &chosen {
        let (index, reader) = &mut sources[pos];
        let index = *index;
        reader.seek(SeekFrom::Start(0)).map_err(FormatError::Io)?;
        let header = read_header(index, reader)?;
        check_header(keys, stripe, index, &header)?;
        let offset = HEADER_LEN as u64 + first_row * CELL_LEN as u64;
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(FormatError::Io)?;
    }

    let mut reader = RowReader {
        k,
        m,
        decoder: None,
        row_buf: vec![0u8; k * CELL_LEN],
        parity: vec![Vec::new(); m],
    };
    let mut carry: Vec<u8> = Vec::with_capacity(k * CELL_LEN + FRAME_CIPHERTEXT_LEN);
    let mut carry_start = geometry.row_cipher_range(first_row).start;
    let mut frame = local_first;
    let mut frame_buf = vec![0u8; FRAME_CIPHERTEXT_LEN];
    let mut written = 0u64;

    for row in first_row..=last_row {
        let cell = geometry.cell_len(row);
        let data = reader.read_row(sources, &chosen, cell)?;
        let held = geometry.row_cipher_range(row);
        let held_len = usize::try_from(held.end - held.start)
            .map_err(|_| FormatError::Internal("row length"))?;
        if data[held_len..].iter().any(|&b| b != 0) {
            return Err(FormatError::NonZeroPadding);
        }
        carry.extend_from_slice(&data[..held_len]);

        while frame <= local_last {
            let start = frame_cipher_offset(frame);
            let end = frame_cipher_offset(frame + 1).min(geometry.cipher_len());
            if end > carry_start + carry.len() as u64 {
                break;
            }
            let from = usize::try_from(start - carry_start)
                .map_err(|_| FormatError::Internal("frame offset"))?;
            let len =
                usize::try_from(end - start).map_err(|_| FormatError::Internal("frame length"))?;
            let body_len = len - TAG_LEN;
            frame_buf[..len].copy_from_slice(&carry[from..from + len]);
            let (body, tag) = frame_buf[..len].split_at_mut(body_len);
            let global = first_frame + frame;
            keys.open_frame(global, body, tag)?;

            let plain_start = stripe_plain.start + frame * FRAME_PLAINTEXT_LEN as u64;
            let lo = range.start.max(plain_start) - plain_start;
            let hi = range.end.min(plain_start + body_len as u64) - plain_start;
            let (lo, hi) = (lo as usize, hi as usize);
            out.write_all(&body[lo..hi]).map_err(write_err)?;
            written += (hi - lo) as u64;

            carry.drain(..from + len);
            carry_start = end;
            frame += 1;
        }
    }
    if frame <= local_last {
        return Err(FormatError::Internal(
            "stripe rows ended before the requested frames",
        ));
    }
    Ok(written)
}

/// Reads one row from the chosen sources and reconstructs any missing data
/// cells.
struct RowReader {
    k: usize,
    m: usize,
    decoder: Option<ReedSolomonDecoder>,
    row_buf: Vec<u8>,
    parity: Vec<Vec<u8>>,
}

impl RowReader {
    fn read_row<R: Read>(
        &mut self,
        sources: &mut [(ShardIndex, R)],
        chosen: &[usize],
        cell: usize,
    ) -> Result<&[u8], FormatError> {
        let k = self.k;
        let mut have_data = vec![false; k];
        for &pos in chosen {
            let (index, reader) = &mut sources[pos];
            let i = usize::from(index.get());
            let target = if i < k {
                have_data[i] = true;
                &mut self.row_buf[i * cell..(i + 1) * cell]
            } else {
                let buf = &mut self.parity[i - k];
                buf.resize(cell, 0);
                &mut buf[..]
            };
            reader.read_exact(target).map_err(read_err(*index))?;
        }
        if have_data.iter().all(|&h| h) {
            return Ok(&self.row_buf[..k * cell]);
        }

        let decoder = match &mut self.decoder {
            Some(decoder) => {
                decoder.reset(k, self.m, cell)?;
                decoder
            }
            empty => empty.insert(ReedSolomonDecoder::new(k, self.m, cell)?),
        };
        for &pos in chosen {
            let i = usize::from(sources[pos].0.get());
            if i < k {
                decoder.add_original_shard(i, &self.row_buf[i * cell..(i + 1) * cell])?;
            } else {
                decoder.add_recovery_shard(i - k, &self.parity[i - k][..cell])?;
            }
        }
        let restored = decoder.decode()?;
        for (i, present) in have_data.iter().enumerate() {
            if !present {
                let cell_bytes = restored
                    .restored_original(i)
                    .ok_or(FormatError::Internal("codec did not restore a data cell"))?;
                self.row_buf[i * cell..(i + 1) * cell].copy_from_slice(cell_bytes);
            }
        }
        Ok(&self.row_buf[..k * cell])
    }
}

/// Reads a whole shard object and checks its header against the expected
/// identity, its exact length, and its trailer MAC. This attributes
/// corruption to one shard index; it does not decrypt anything.
pub fn verify_shard_object<R: Read>(
    keys: &VersionKeys,
    stripe: u64,
    index: ShardIndex,
    reader: &mut R,
) -> Result<(), FormatError> {
    let id = keys.identity();
    if index.get() >= id.profile().total_shards() {
        return Err(FormatError::NoSuchShardIndex(index.get()));
    }
    let geometry = id.stripe_geometry(stripe)?;
    let mut raw = [0u8; HEADER_LEN];
    reader.read_exact(&mut raw).map_err(read_err(index))?;
    let header = ShardHeader::parse(&raw)?;
    check_header(keys, stripe, index, &header)?;
    let mut mac = keys.shard_mac()?;
    mac.update(&raw);

    let mut remaining = geometry.payload_len();
    let mut buf = vec![0u8; CELL_LEN];
    while remaining > 0 {
        let n = usize::try_from(remaining.min(CELL_LEN as u64))
            .map_err(|_| FormatError::Internal("payload chunk"))?;
        reader.read_exact(&mut buf[..n]).map_err(read_err(index))?;
        mac.update(&buf[..n]);
        remaining -= n as u64;
    }
    let mut tag = [0u8; TRAILER_LEN];
    reader.read_exact(&mut tag).map_err(read_err(index))?;
    mac.verify_slice(&tag)
        .map_err(|_| FormatError::ShardIntegrity { index: index.get() })?;
    let mut extra = [0u8; 1];
    loop {
        match reader.read(&mut extra) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(FormatError::TrailingBytes { index: index.get() }),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(FormatError::Io(e)),
        }
    }
}
