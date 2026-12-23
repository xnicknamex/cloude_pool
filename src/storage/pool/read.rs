//! The read path (ADR 0007 section 3, ADR 0011): k distinct verified indexes
//! per stripe, from any hosts, fetched row by row.
//!
//! A read walks its range in windows of [`PoolOptions::read_window_frames`]
//! frames. For each stripe it chooses k sources (data indexes first) and
//! fetches each one's header once. For each window it fetches, with ranged
//! gets, only the rows that hold the window's frames. Rows already fetched
//! for the previous window are kept, never fetched twice. The existing
//! decoder then runs on a blocking worker over readers that hold just the
//! header and those rows; it authenticates every frame before releasing its
//! plaintext.
//!
//! Fetching and decoding run ahead of the sink by at most
//! [`PoolOptions::read_ahead`] windows, through a bounded channel, so
//! downloads overlap sending. Both halves run in the caller's task; nothing
//! is spawned except the blocking decode, which finishes its one window.
//!
//! A source much slower than the others is replaced after its window, once
//! per account and read, while a copy on another account is left.
//!
//! Memory per read is about `read_ahead + 2` windows of plaintext plus, per
//! source, the window's rows and one more (a frame can straddle two rows):
//! `(read_ahead + 2) * W * 64 KiB + k * (rows(W) + 1) * 64 KiB` for a
//! window of W frames.
//!
//! [`PoolOptions::read_window_frames`]: super::PoolOptions::read_window_frames
//! [`PoolOptions::read_ahead`]: super::PoolOptions::read_ahead

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream};
use sqlx::SqliteConnection;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use super::rows::{self, ShardRow};
use super::write::fetch;
use super::{Pool, PoolError, remove_staging};
use crate::hosts::{AccountId, Sink};
use crate::metadata::{BEGIN_READ, in_transaction};
use crate::namespace::{
    self, FileVersionId, NamespaceError, NamespacePath, NodeKind, VersionState,
};
use crate::storage::format::{
    FRAME_PLAINTEXT_LEN, FormatError, HEADER_LEN, ShardHeader, ShardIndex, StripeGeometry,
    VersionIdentity, VersionKeys, decode_stripe_range, verify_shard_object,
};

/// One chosen shard object of a stripe: its checked header and the cells of
/// a contiguous run of rows.
struct Source {
    index: ShardIndex,
    row: ShardRow,
    header: [u8; HEADER_LEN],
    /// First row held in `cells`.
    rows_start: u64,
    /// Row after the last one held.
    rows_end: u64,
    cells: Vec<u8>,
}

impl Source {
    /// Keeps only rows from `first` on, so a window never refetches a row the
    /// previous one already holds. Rows before `first` are full rows.
    fn keep_from(&mut self, first: u64, geometry: &StripeGeometry) {
        if first < self.rows_start || first >= self.rows_end {
            self.cells.clear();
            self.rows_start = first;
            self.rows_end = first;
        } else if first > self.rows_start {
            let drop = geometry.rows_object_range(self.rows_start, first - 1);
            let n = usize::try_from(drop.end - drop.start).unwrap_or(usize::MAX);
            self.cells.drain(..n.min(self.cells.len()));
            self.rows_start = first;
        }
    }
}

/// The copies of a stripe that are not in use as sources.
struct Candidates {
    /// Per index, data indexes first, hosts in id order.
    pending: BTreeMap<u8, VecDeque<ShardRow>>,
    /// Copies on accounts that were late: used when nothing else is left.
    late: Vec<ShardRow>,
    /// The late ones are in use: no copy is better than another.
    exhausted: bool,
}

/// A fetch is late if it takes this long and [`LATE_FACTOR`] times as long
/// as the fastest one of the same window.
const LATE: Duration = Duration::from_millis(200);
const LATE_FACTOR: u32 = 4;

/// What a window's fetch did to one source.
enum Fetched {
    /// How long it took; `None` if it held the rows already.
    Ok(Option<Duration>),
    /// The copy failed (backend error, wrong length, or no backend): drop it.
    Failed,
}

impl Candidates {
    fn add(&mut self, row: ShardRow) {
        self.pending
            .entry(row.index.get())
            .or_default()
            .push_back(row);
    }

    /// Whether a copy that was not late can take the place of `index`.
    fn replaces(&self, sources: &[Source], index: ShardIndex) -> bool {
        !self.exhausted
            && self.pending.iter().any(|(other, copies)| {
                let used = |s: &Source| s.index != index && s.index.get() == *other;
                !copies.is_empty() && !sources.iter().any(used)
            })
    }
}

/// The header and fetched rows of one source as the decoder sees them: a
/// shard object of which only those bytes exist.
struct WindowReader<'a> {
    header: &'a [u8; HEADER_LEN],
    rows_offset: u64,
    cells: &'a [u8],
    pos: u64,
}

impl Read for WindowReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let header_len = HEADER_LEN as u64;
        let (bytes, at) = if self.pos < header_len {
            (&self.header[..], self.pos)
        } else if self.pos >= self.rows_offset
            && self.pos < self.rows_offset + self.cells.len() as u64
        {
            (self.cells, self.pos - self.rows_offset)
        } else {
            // The decoder reads only the header and the rows it was given;
            // anything else is a bug here, never shard damage.
            return Err(io::Error::other("read outside the fetched rows"));
        };
        let at = usize::try_from(at).map_err(io::Error::other)?;
        let n = buf.len().min(bytes.len() - at);
        buf[..n].copy_from_slice(&bytes[at..at + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for WindowReader<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match to {
            SeekFrom::Start(pos) => {
                self.pos = pos;
                Ok(pos)
            }
            _ => Err(io::Error::other("only absolute seeks are supported")),
        }
    }
}

impl Pool {
    /// Writes plaintext bytes `range` of a committed version (current or
    /// retained) to `sink` and returns how many were written.
    ///
    /// Only authenticated plaintext is written. On error, `sink` may hold a
    /// verified prefix of the range, never unverified or filler bytes.
    pub async fn read(
        &self,
        version: FileVersionId,
        range: Range<u64>,
        sink: Sink<'_>,
    ) -> Result<u64, PoolError> {
        // Before the plan: a removal waits for it (see `pins`).
        let _pin = self.pins.pin(version);
        let (identity, shards) = self.read_plan(version, &range).await?;
        if range.is_empty() {
            return Ok(0);
        }
        let identity = identity.ok_or(PoolError::NoContent(version))?;
        if identity.key_id() != self.keys.key_id {
            return Err(PoolError::KeyUnavailable(identity.key_id().get()));
        }
        let keys = Arc::new(VersionKeys::derive(&self.keys.data_key, &identity)?);
        let mut by_stripe: BTreeMap<u64, Vec<ShardRow>> = BTreeMap::new();
        for row in shards {
            by_stripe.entry(row.stripe).or_default().push(row);
        }
        let first = identity.stripe_of_offset(range.start)?;
        let last = identity.stripe_of_offset(range.end - 1)?;

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(self.options.read_ahead);
        let produce = async move {
            let mut late = HashSet::new();
            for stripe in first..=last {
                let plain = identity.stripe_plaintext_range(stripe)?;
                let part = range.start.max(plain.start)..range.end.min(plain.end);
                let candidates = by_stripe.remove(&stripe).unwrap_or_default();
                self.read_stripe(&keys, stripe, part, candidates, &mut late, &tx)
                    .await?;
            }
            Ok::<(), PoolError>(())
        };
        let consume = async {
            let mut written = 0u64;
            while let Some(plain) = rx.recv().await {
                sink.write_all(&plain).await.map_err(PoolError::Sink)?;
                written += plain.len() as u64;
            }
            Ok::<u64, PoolError>(written)
        };
        // A producer error ends the read at once; windows still queued are
        // dropped, so the sink holds a verified prefix.
        let ((), written) = tokio::try_join!(produce, consume)?;
        sink.flush().await.map_err(PoolError::Sink)?;
        Ok(written)
    }

    /// The version's identity and stored shards, if `range` can be read.
    async fn read_plan(
        &self,
        version: FileVersionId,
        range: &Range<u64>,
    ) -> Result<(Option<VersionIdentity>, Vec<ShardRow>), PoolError> {
        let pool_id = self.pool_id;
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let v = namespace::file_version_in(conn, version).await?;
                if v.state != VersionState::Committed {
                    return Err(PoolError::NotReadable {
                        version,
                        state: v.state,
                    });
                }
                if range.start > range.end || range.end > v.size_bytes {
                    return Err(PoolError::RangeNotSatisfiable {
                        start: range.start,
                        end: range.end,
                        len: v.size_bytes,
                    });
                }
                let identity = rows::identity(conn, pool_id, version, v.size_bytes).await?;
                let shards = match &identity {
                    Some(identity) if !range.is_empty() => {
                        let first = identity.stripe_of_offset(range.start)?;
                        let last = identity.stripe_of_offset(range.end - 1)?;
                        rows::stored_shards(conn, version, first..=last).await?
                    }
                    _ => Vec::new(),
                };
                Ok((identity, shards))
            },
        )
        .await
    }

    /// Reads from the current version of the file at `path`.
    pub async fn read_path(
        &self,
        path: &NamespacePath,
        range: Range<u64>,
        sink: Sink<'_>,
    ) -> Result<u64, PoolError> {
        let node = self.namespace.stat(path).await?;
        if node.kind != NodeKind::File {
            return Err(NamespaceError::IsADirectory(path.clone()).into());
        }
        let version = node
            .current_version
            .ok_or_else(|| PoolError::Corrupt("file without a current version".into()))?;
        self.read(version, range, sink).await
    }

    /// Decodes `part` of one stripe window by window and sends each window's
    /// verified plaintext to `tx`. Accounts found to be late are added to
    /// `late` and replaced while other copies are left.
    async fn read_stripe(
        &self,
        keys: &Arc<VersionKeys>,
        stripe: u64,
        part: Range<u64>,
        candidates: Vec<ShardRow>,
        late: &mut HashSet<AccountId>,
        tx: &mpsc::Sender<Vec<u8>>,
    ) -> Result<(), PoolError> {
        let identity = *keys.identity();
        let geometry = identity.stripe_geometry(stripe)?;
        let stripe_start = identity.stripe_plaintext_range(stripe)?.start;
        let window = u64::from(self.options.read_window_frames) * FRAME_PLAINTEXT_LEN as u64;
        let mut left = Candidates {
            pending: BTreeMap::new(),
            late: Vec::new(),
            exhausted: false,
        };
        for row in candidates {
            if late.contains(&row.account) {
                left.late.push(row);
            } else {
                left.add(row);
            }
        }
        let mut sources: Vec<Source> = Vec::new();
        let mut pos = part.start;
        while pos < part.end {
            // Windows are whole frames counted from the stripe start, so
            // every window but the first and last decodes exactly W frames.
            let frame_start = stripe_start + (pos - stripe_start) / window * window;
            let end = (frame_start + window).min(part.end);
            let (first_row, last_row) = identity.rows_for_range(stripe, &(pos..end))?;
            let plain = loop {
                self.fill_sources(keys, stripe, &mut sources, &mut left, first_row)
                    .await?;
                let (failed, slow) = self
                    .fetch_rows(&geometry, &mut sources, first_row, last_row)
                    .await;
                if !failed.is_empty() {
                    sources.retain(|s| !failed.contains(&s.index));
                    continue;
                }
                let (back, decoded) = decode_window(keys, stripe, sources, pos..end).await?;
                sources = back;
                match decoded {
                    Ok(plain) => {
                        // Not kept waiting for by every further window.
                        for index in slow {
                            if left.replaces(&sources, index)
                                && let Some(at) = sources.iter().position(|s| s.index == index)
                            {
                                let source = sources.swap_remove(at);
                                late.insert(source.row.account);
                                left.late.push(source.row);
                            }
                        }
                        break plain;
                    }
                    Err(FormatError::Io(e)) => {
                        return Err(PoolError::Corrupt(format!("window decode: {e}")));
                    }
                    Err(error) => {
                        let bad = self.attribute(keys, stripe, &sources, &error).await?;
                        if bad.is_empty() {
                            return Err(error.into());
                        }
                        sources.retain(|s| !bad.contains(&s.index));
                    }
                }
            };
            if tx.send(plain).await.is_err() {
                // The consumer stopped (sink error); its error is returned.
                return Ok(());
            }
            pos = end;
        }
        Ok(())
    }

    /// Adds sources until there are k distinct indexes, fetching and
    /// checking each new one's header. Each stored copy is tried at most
    /// once.
    async fn fill_sources(
        &self,
        keys: &VersionKeys,
        stripe: u64,
        sources: &mut Vec<Source>,
        left: &mut Candidates,
        first_row: u64,
    ) -> Result<(), PoolError> {
        let k = usize::from(keys.identity().profile().data_shards());
        while sources.len() < k {
            let have: Vec<u8> = sources.iter().map(|s| s.index.get()).collect();
            let batch: Vec<ShardRow> = left
                .pending
                .iter_mut()
                .filter(|(index, _)| !have.contains(index))
                .filter_map(|(_, copies)| copies.pop_front())
                .take(k - sources.len())
                .collect();
            if batch.is_empty() && !left.late.is_empty() {
                left.exhausted = true;
                for row in std::mem::take(&mut left.late) {
                    left.add(row);
                }
                continue;
            }
            if batch.is_empty() {
                return Err(PoolError::NotEnoughShards {
                    stripe,
                    needed: keys.identity().profile().data_shards(),
                    found: sources.len(),
                });
            }
            let identity = *keys.identity();
            // Futures are lazy: building them all starts nothing; the
            // buffer runs at most `parallel_transfers` at once.
            let opens: Vec<_> = batch
                .into_iter()
                .map(|row| self.open_source(row, identity, stripe, first_row))
                .collect();
            let fetched: Vec<Option<Source>> = stream::iter(opens)
                .buffer_unordered(self.options.parallel_transfers)
                .collect()
                .await;
            sources.extend(fetched.into_iter().flatten());
        }
        Ok(())
    }

    /// Fetches the header of the shard object `row` and opens it as a
    /// source, or `None` if it cannot be fetched or belongs elsewhere. A
    /// method, for the reason given at [`Pool::fetch_source_rows`].
    async fn open_source(
        &self,
        row: ShardRow,
        identity: VersionIdentity,
        stripe: u64,
        first_row: u64,
    ) -> Option<Source> {
        let backend = self.backends.get(row.account)?;
        let mut raw = Vec::with_capacity(HEADER_LEN);
        backend
            .get(&row.name, 0..HEADER_LEN as u64, &mut raw)
            .await
            .ok()?;
        let header: [u8; HEADER_LEN] = raw.try_into().ok()?;
        // A header of another pool, version, stripe, or index is this
        // copy's fault: drop it before reading its rows.
        let expected = ShardHeader {
            identity,
            stripe,
            index: row.index,
        };
        if ShardHeader::parse(&header).ok()? != expected {
            return None;
        }
        Some(Source {
            index: row.index,
            row,
            header,
            rows_start: first_row,
            rows_end: first_row,
            cells: Vec::new(),
        })
    }

    /// Makes every source hold rows `first..=last`, fetching only those it
    /// lacks. Returns the indexes whose fetch failed, and those that were
    /// late.
    async fn fetch_rows(
        &self,
        geometry: &StripeGeometry,
        sources: &mut [Source],
        first: u64,
        last: u64,
    ) -> (Vec<ShardIndex>, Vec<ShardIndex>) {
        let fetches: Vec<_> = sources
            .iter_mut()
            .map(|source| self.fetch_source_rows(source, geometry, first, last))
            .collect();
        let results: Vec<(ShardIndex, Fetched)> = stream::iter(fetches)
            .buffer_unordered(self.options.parallel_transfers)
            .collect()
            .await;
        let mut failed = Vec::new();
        let mut took = Vec::new();
        for (index, fetched) in results {
            match fetched {
                Fetched::Ok(Some(time)) => took.push((index, time)),
                Fetched::Ok(None) => {}
                Fetched::Failed => failed.push(index),
            }
        }
        let fastest = took.iter().map(|t| t.1).min().unwrap_or_default();
        let limit = LATE.max(fastest * LATE_FACTOR);
        let late = took.into_iter().filter(|t| t.1 >= limit).map(|t| t.0);
        (failed, late.collect())
    }

    /// Makes `source` hold rows up to `last`, fetching only those it lacks.
    ///
    /// A method whose futures are built before buffering: a closure inside
    /// the buffered stream makes the read future fail rustc's `Send` check
    /// (rust-lang/rust#64552), and the WebDAV handler needs it `Send`.
    async fn fetch_source_rows(
        &self,
        source: &mut Source,
        geometry: &StripeGeometry,
        first: u64,
        last: u64,
    ) -> (ShardIndex, Fetched) {
        source.keep_from(first, geometry);
        if source.rows_end > last {
            return (source.index, Fetched::Ok(None));
        }
        let wanted = geometry.rows_object_range(source.rows_end, last);
        let Some(backend) = self.backends.get(source.row.account) else {
            return (source.index, Fetched::Failed);
        };
        let before = source.cells.len();
        let expected = usize::try_from(wanted.end - wanted.start).unwrap_or(usize::MAX);
        source.cells.reserve(expected);
        let start = Instant::now();
        let ok = backend
            .get(&source.row.name, wanted, &mut source.cells)
            .await
            .is_ok();
        if ok && source.cells.len() - before == expected {
            source.rows_end = last + 1;
            (source.index, Fetched::Ok(Some(start.elapsed())))
        } else {
            (source.index, Fetched::Failed)
        }
    }

    /// The shard indexes to blame for a decode failure: the one the error
    /// names, or every source whose whole object fails its check. The whole
    /// objects are downloaded to staging for that check only; it runs when
    /// a frame fails authentication, which a healthy pool never sees.
    async fn attribute(
        &self,
        keys: &Arc<VersionKeys>,
        stripe: u64,
        sources: &[Source],
        error: &FormatError,
    ) -> Result<Vec<ShardIndex>, PoolError> {
        let named = match error {
            FormatError::IdentityMismatch { index }
            | FormatError::Truncated { index }
            | FormatError::TrailingBytes { index }
            | FormatError::ShardIntegrity { index } => Some(ShardIndex::new(*index)),
            _ => None,
        };
        if let Some(index) = named {
            return Ok(vec![index]);
        }
        let mut bad = Vec::new();
        for source in sources {
            let Some(backend) = self.backends.get(source.row.account) else {
                bad.push(source.index);
                continue;
            };
            let path = self.staging_path("r");
            let fetched = fetch(backend.as_ref(), &source.row.name, source.row.len, &path).await;
            let verdict = match fetched {
                Ok(Ok(())) => verify_staged(keys, stripe, source.index, path.clone()).await,
                Ok(Err(_)) => Ok(false),
                Err(e) => Err(e),
            };
            remove_staging(&[path]).await;
            if !verdict? {
                bad.push(source.index);
            }
        }
        Ok(bad)
    }
}

/// Decodes `range` from the sources' fetched rows on a blocking worker and
/// hands the sources back. The outer error is local; the inner one is the
/// format's verdict on the shards.
async fn decode_window(
    keys: &Arc<VersionKeys>,
    stripe: u64,
    sources: Vec<Source>,
    range: Range<u64>,
) -> Result<(Vec<Source>, Result<Vec<u8>, FormatError>), PoolError> {
    let keys = Arc::clone(keys);
    tokio::task::spawn_blocking(move || {
        let geometry = keys.identity().stripe_geometry(stripe);
        let result = geometry.and_then(|geometry| {
            let mut readers: Vec<(ShardIndex, WindowReader<'_>)> = sources
                .iter()
                .map(|s| {
                    let rows_offset = if s.rows_end > s.rows_start {
                        geometry.rows_object_range(s.rows_start, s.rows_start).start
                    } else {
                        u64::MAX
                    };
                    (
                        s.index,
                        WindowReader {
                            header: &s.header,
                            rows_offset,
                            cells: &s.cells,
                            pos: 0,
                        },
                    )
                })
                .collect();
            let capacity = usize::try_from(range.end - range.start).unwrap_or(0);
            let mut out = Vec::with_capacity(capacity);
            decode_stripe_range(&keys, stripe, &mut readers, range, &mut out).map(|_| out)
        });
        (sources, result)
    })
    .await
    .map_err(|e| PoolError::Worker(e.to_string()))
}

/// Checks one staged whole object on a blocking worker.
async fn verify_staged(
    keys: &Arc<VersionKeys>,
    stripe: u64,
    index: ShardIndex,
    path: PathBuf,
) -> Result<bool, PoolError> {
    let keys = Arc::clone(keys);
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path).map_err(PoolError::Staging)?;
        Ok(verify_shard_object(&keys, stripe, index, &mut file).is_ok())
    })
    .await
    .map_err(|e| PoolError::Worker(e.to_string()))?
}
