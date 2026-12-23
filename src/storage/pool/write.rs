//! The write path: stage, encode stripe by stripe, upload, record.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::{StreamExt, stream};
use sqlx::SqliteConnection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::rows::{self, to_u64};
use super::{
    HostCopy, Pool, PoolError, ShardFailure, ShardState, StagedGuard, now_ms, remove_staging,
};
use crate::hosts::{AccountId, Backend, BackendError, Body, HostId, ObjectName};
use crate::metadata::{BEGIN_WRITE, in_transaction};
use crate::namespace::{self, FileVersionId};
use crate::storage::format::{
    EncodedShard, FRAME_PLAINTEXT_LEN, Profile, ShardIndex, TRAILER_LEN, VersionIdentity,
    VersionKeys, VersionSalt, encode_stripe, verify_shard_object,
};
use crate::storage::placement::{Blocked, HostPlan, Purpose, ReserveRequest, reserve_in};

/// Plaintext chunks buffered between the body reader and the encoder.
const FEED_DEPTH: usize = 2;
/// Put attempts per shard when a consistent backend proves the first
/// attempt stored nothing.
const PUT_ATTEMPTS: u32 = 2;

/// A version whose upload finished with at least one complete host. It is
/// still invisible until [`Pool::commit`].
#[derive(Debug)]
pub struct StagedWrite {
    pub version: FileVersionId,
    /// Shard counts per placed host. Empty for an empty version.
    pub hosts: Vec<HostCopy>,
    /// Requested hosts that could not be planned, and why.
    pub blocked: Vec<(HostId, Blocked)>,
    /// Shards that did not reach `stored`.
    pub failures: Vec<ShardFailure>,
}

type Placements = Vec<(HostId, Vec<Vec<AccountId>>)>;

pub(super) struct Upload {
    pub(super) host: HostId,
    pub(super) stripe: u64,
    pub(super) index: ShardIndex,
    pub(super) account: AccountId,
    pub(super) name: ObjectName,
    pub(super) path: PathBuf,
    pub(super) len: u64,
    pub(super) mac: [u8; TRAILER_LEN],
}

pub(super) enum Outcome {
    Stored,
    /// The object may exist; the row stays `planned`.
    Unknown(Option<BackendError>),
    /// The object surely does not exist.
    Absent(Option<BackendError>),
}

impl Pool {
    /// Uploads `len` bytes of `body` as a new staged version on `hosts`.
    ///
    /// Returns once every stripe has been uploaded to every placed host, or
    /// fails if no host can be complete. A failure after staging abandons
    /// the version and deletes its objects ([`PoolError::WriteAborted`]).
    /// Nothing becomes visible until [`Pool::commit`]. If this future is
    /// dropped, [`Pool::abandon_dropped`] abandons what it staged; so does
    /// a failed abandonment. A caller that may be dropped before it commits
    /// guards the returned version with [`Pool::guard_staged`].
    pub async fn write(
        &self,
        hosts: &[HostId],
        len: u64,
        body: Body<'_>,
    ) -> Result<StagedWrite, PoolError> {
        let mut guard = self.empty_guard();
        let result = self.write_guarded(hosts, len, body, &mut guard).await;
        if result.is_ok() {
            guard.disarm();
        }
        result
    }

    /// [`Pool::write`] that records the version in `guard` from the moment
    /// it is staged until it is abandoned; on success it stays there.
    pub(super) async fn write_guarded(
        &self,
        hosts: &[HostId],
        len: u64,
        body: Body<'_>,
        guard: &mut StagedGuard,
    ) -> Result<StagedWrite, PoolError> {
        let now = now_ms()?;
        if len == 0 {
            let version = in_transaction(
                &self.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| {
                    Ok::<_, PoolError>(namespace::stage_version_in(conn, 0, now).await?.id)
                },
            )
            .await?;
            guard.push(version);
            return match ensure_ended(body, 0).await {
                Ok(()) => Ok(StagedWrite {
                    version,
                    hosts: Vec::new(),
                    blocked: Vec::new(),
                    failures: Vec::new(),
                }),
                Err(cause) => self.abort(version, cause, guard).await,
            };
        }
        let (version, identity, placements, blocked) = self.begin(hosts, len, now).await?;
        guard.push(version);
        let result = async {
            let failures = self.upload(version, &identity, &placements, body).await?;
            let hosts = self.host_copies(version).await?;
            if hosts.iter().any(HostCopy::is_complete) {
                Ok(StagedWrite {
                    version,
                    hosts,
                    blocked,
                    failures,
                })
            } else {
                Err(PoolError::NoCompleteHost {
                    version,
                    hosts,
                    blocked,
                    failures,
                })
            }
        }
        .await;
        match result {
            Ok(staged) => Ok(staged),
            Err(cause) => self.abort(version, cause, guard).await,
        }
    }

    async fn abort<T>(
        &self,
        version: FileVersionId,
        cause: PoolError,
        guard: &mut StagedGuard,
    ) -> Result<T, PoolError> {
        let cleanup = self.abandon(version).await.ok();
        if cleanup.is_some() {
            guard.release(version);
        }
        Err(PoolError::WriteAborted {
            version,
            cause: Box::new(cause),
            cleanup,
        })
    }

    /// Stages the version, its content row, reservations, and planned shard
    /// rows in one transaction. On error nothing is recorded.
    async fn begin(
        &self,
        hosts: &[HostId],
        len: u64,
        now: i64,
    ) -> Result<
        (
            FileVersionId,
            VersionIdentity,
            Placements,
            Vec<(HostId, Blocked)>,
        ),
        PoolError,
    > {
        let profile = Profile::for_plaintext_len(len).ok_or(PoolError::Corrupt(
            "non-empty version without profile".into(),
        ))?;
        let fps = self
            .options
            .frames_per_stripe
            .unwrap_or_else(|| profile.default_frames_per_stripe());
        let mut salt = [0u8; 32];
        getrandom::fill(&mut salt).map_err(|e| PoolError::Random(e.to_string()))?;
        let (pool_id, key_id, policy) = (self.pool_id, self.keys.key_id, self.options.placement);
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let version = namespace::stage_version_in(conn, len, now).await?.id;
                let identity = VersionIdentity::new(
                    pool_id,
                    key_id,
                    to_u64(version.get(), "version id")?,
                    VersionSalt::from_bytes(salt),
                    len,
                    profile,
                    fps,
                )?;
                rows::insert_content(conn, version, &identity).await?;
                let mut unavailable = HashSet::new();
                for &host in hosts {
                    unavailable.extend(self.unavailable_on(conn, host).await?);
                }
                let request = ReserveRequest {
                    version,
                    identity: &identity,
                    hosts,
                    unavailable: &unavailable,
                    purpose: Purpose::Write,
                    policy,
                };
                let plans = reserve_in(conn, request, now).await?;
                if plans.iter().all(|plan| plan.outcome.is_err()) {
                    for plan in &plans {
                        if self.only_out(conn, plan).await? {
                            return Err(PoolError::HostsOut { plans });
                        }
                    }
                    return Err(PoolError::NoHostPlaced { plans });
                }
                let mut placements = Vec::new();
                let mut blocked = Vec::new();
                for plan in plans {
                    match plan.outcome {
                        Ok(placement) => {
                            for (stripe, accounts) in placement.stripes.iter().enumerate() {
                                for (index, &account) in accounts.iter().enumerate() {
                                    let index = u8::try_from(index)
                                        .map_err(|_| PoolError::Corrupt("index".into()))?;
                                    rows::insert_planned(
                                        conn,
                                        &identity,
                                        plan.host,
                                        stripe as u64,
                                        ShardIndex::new(index),
                                        account,
                                    )
                                    .await?;
                                }
                            }
                            placements.push((plan.host, placement.stripes));
                        }
                        Err(reason) => blocked.push((plan.host, reason)),
                    }
                }
                Ok((version, identity, placements, blocked))
            },
        )
        .await
    }

    /// Whether the plan failed only because accounts of its host are out.
    async fn only_out(
        &self,
        conn: &mut SqliteConnection,
        plan: &HostPlan,
    ) -> Result<bool, PoolError> {
        let (needed, usable) = match &plan.outcome {
            Ok(_) => return Ok(false),
            Err(Blocked::TooFewEligibleAccounts { needed, eligible }) => (*needed, *eligible),
            Err(Blocked::InsufficientCapacity {
                needed, fitting, ..
            }) => (*needed, *fitting),
        };
        let active: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE host_id = ? AND lifecycle = 'active'",
        )
        .bind(plan.host.get())
        .fetch_all(&mut *conn)
        .await?;
        let out = active
            .into_iter()
            .filter(|&id| self.backends.is_out(AccountId::new(id)))
            .count();
        Ok(out > 0 && usable + out >= usize::from(needed))
    }

    /// Encodes and uploads every stripe. A host stops receiving shards after
    /// its first failed shard (it can no longer be complete; repair is M6),
    /// and the upload stops early once no host can be complete.
    async fn upload(
        &self,
        version: FileVersionId,
        identity: &VersionIdentity,
        placements: &Placements,
        body: Body<'_>,
    ) -> Result<Vec<ShardFailure>, PoolError> {
        let keys = Arc::new(VersionKeys::derive(&self.keys.data_key, identity)?);
        let shards = usize::from(identity.profile().total_shards());
        let mut failed_hosts = HashSet::new();
        let mut failures = Vec::new();
        // Last stripe each host was sent; later rows were never attempted.
        let mut last_attempted: HashMap<HostId, u64> = HashMap::new();
        for stripe in 0..identity.stripe_count() {
            let plain = identity.stripe_plaintext_range(stripe)?;
            // Named by version, for `Pool::abandon_dropped`.
            let kind = format!("{}-w", version.get());
            let paths: Vec<PathBuf> = (0..shards).map(|_| self.staging_path(&kind)).collect();
            let encoded = self
                .encode(
                    Arc::clone(&keys),
                    stripe,
                    plain.clone(),
                    identity.plaintext_len(),
                    paths.clone(),
                    &mut *body,
                )
                .await;
            let encoded = match encoded {
                Ok(encoded) => encoded,
                Err(e) => {
                    remove_staging(&paths).await;
                    return Err(e);
                }
            };
            let uploads = stripe_uploads(
                identity,
                stripe,
                placements,
                &failed_hosts,
                &encoded,
                &paths,
            )?;
            for upload in &uploads {
                last_attempted.insert(upload.host, stripe);
            }
            let results: Vec<Result<(Upload, Outcome), PoolError>> = stream::iter(uploads)
                .map(|upload| {
                    let keys = Arc::clone(&keys);
                    async move {
                        let outcome = self.put_shard(&keys, &upload).await?;
                        Ok((upload, outcome))
                    }
                })
                .buffer_unordered(self.options.parallel_transfers)
                .collect()
                .await;
            remove_staging(&paths).await;
            let results: Vec<(Upload, Outcome)> = results.into_iter().collect::<Result<_, _>>()?;
            in_transaction(
                &self.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| {
                    for (upload, outcome) in &results {
                        let (state, mac) = match outcome {
                            Outcome::Stored => (ShardState::Stored, Some(&upload.mac)),
                            Outcome::Unknown(_) => continue,
                            Outcome::Absent(_) => (ShardState::Absent, None),
                        };
                        rows::set_state(
                            conn,
                            version,
                            upload.host,
                            upload.stripe,
                            upload.index,
                            state,
                            mac,
                        )
                        .await?;
                    }
                    Ok::<_, PoolError>(())
                },
            )
            .await?;
            for (upload, outcome) in results {
                let (state, error) = match outcome {
                    Outcome::Stored => continue,
                    Outcome::Unknown(error) => (ShardState::Planned, error),
                    Outcome::Absent(error) => (ShardState::Absent, error),
                };
                failed_hosts.insert(upload.host);
                failures.push(ShardFailure {
                    host: upload.host,
                    stripe: upload.stripe,
                    index: upload.index.get(),
                    account: upload.account,
                    state,
                    error,
                });
            }
            if placements
                .iter()
                .all(|(host, _)| failed_hosts.contains(host))
            {
                self.mark_unattempted(version, placements, &last_attempted)
                    .await?;
                return Ok(failures);
            }
        }
        self.mark_unattempted(version, placements, &last_attempted)
            .await?;
        ensure_ended(body, identity.plaintext_len()).await?;
        Ok(failures)
    }

    /// Rows of stripes a host was never sent are known to be absent.
    async fn mark_unattempted(
        &self,
        version: FileVersionId,
        placements: &Placements,
        last_attempted: &HashMap<HostId, u64>,
    ) -> Result<(), PoolError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                for (host, _) in placements {
                    let after = match last_attempted.get(host) {
                        Some(&stripe) => rows::to_i64(stripe)?,
                        None => -1,
                    };
                    rows::mark_absent_after(conn, version, *host, after).await?;
                }
                Ok::<_, PoolError>(())
            },
        )
        .await
    }

    /// Encodes one stripe on a blocking worker into staging files, fed from
    /// the body through a bounded channel. Only ciphertext reaches disk.
    pub(super) async fn encode(
        &self,
        keys: Arc<VersionKeys>,
        stripe: u64,
        plain: std::ops::Range<u64>,
        total: u64,
        paths: Vec<PathBuf>,
        body: Body<'_>,
    ) -> Result<Vec<EncodedShard>, PoolError> {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(FEED_DEPTH);
        let worker = tokio::task::spawn_blocking(move || {
            let encoded = (|| {
                let mut files = Vec::with_capacity(paths.len());
                for path in &paths {
                    files.push(std::fs::File::create_new(path).map_err(PoolError::Staging)?);
                }
                let mut reader = ChannelReader {
                    rx,
                    chunk: Vec::new(),
                    pos: 0,
                };
                Ok::<_, PoolError>(encode_stripe(&keys, stripe, &mut reader, &mut files)?)
            })();
            // The worker outlives a dropped write, whose body then ends
            // short: it removes its own files, which may appear after
            // `Pool::abandon_dropped` looked.
            if encoded.is_err() {
                for path in &paths {
                    let _ = std::fs::remove_file(path);
                }
            }
            encoded
        });
        let feed = async move {
            let mut offset = plain.start;
            while offset < plain.end {
                let want = (plain.end - offset).min(FRAME_PLAINTEXT_LEN as u64) as usize;
                let mut chunk = vec![0u8; want];
                let n = body.read(&mut chunk).await.map_err(PoolError::Body)?;
                if n == 0 {
                    return Err(PoolError::BodyTooShort {
                        expected: total,
                        got: offset,
                    });
                }
                chunk.truncate(n);
                offset += n as u64;
                if tx.send(chunk).await.is_err() {
                    // The encoder stopped; its result carries the reason.
                    break;
                }
            }
            Ok(())
        };
        let (fed, encoded) = tokio::join!(feed, worker);
        fed?;
        encoded.map_err(|e| PoolError::Worker(e.to_string()))?
    }

    /// Puts one shard object, reconciling an ambiguous outcome.
    pub(super) async fn put_shard(
        &self,
        keys: &Arc<VersionKeys>,
        upload: &Upload,
    ) -> Result<Outcome, PoolError> {
        let Some(backend) = self.backends.get(upload.account) else {
            return Ok(Outcome::Absent(None));
        };
        let mut last_cause = None;
        for _ in 0..PUT_ATTEMPTS {
            let mut file = tokio::fs::File::open(&upload.path)
                .await
                .map_err(PoolError::Staging)?;
            let cause = match backend.put(&upload.name, upload.len, &mut file).await {
                Ok(stored) if stored.len == upload.len => return Ok(Outcome::Stored),
                Ok(_) => return Ok(Outcome::Unknown(None)),
                // G2: nothing was published and nothing will be.
                Err(e) if !e.put_needs_reconciliation() => return Ok(Outcome::Absent(Some(e))),
                Err(e) => e,
            };
            match backend.head(&upload.name).await {
                Ok(found) if found.len == upload.len => {
                    return if self.verify_remote(backend.as_ref(), keys, upload).await? {
                        Ok(Outcome::Stored)
                    } else {
                        Ok(Outcome::Unknown(Some(cause)))
                    };
                }
                // G4: the backend promises that an ambiguous put `head`
                // cannot find never appears, so the attempt stored nothing
                // and another is safe. Listing consistency (G5) says nothing
                // about this.
                // A put that was cut off is no such outcome: it may still
                // be running.
                Err(BackendError::NotFound)
                    if backend.capabilities().settled_put_absence
                        && !matches!(cause, BackendError::TimedOut) =>
                {
                    last_cause = Some(cause);
                }
                _ => return Ok(Outcome::Unknown(Some(cause))),
            }
        }
        Ok(Outcome::Absent(last_cause))
    }

    /// Downloads an object that a reconciled put left behind and checks that
    /// it is exactly the shard this write produced.
    async fn verify_remote(
        &self,
        backend: &dyn Backend,
        keys: &Arc<VersionKeys>,
        upload: &Upload,
    ) -> Result<bool, PoolError> {
        // Named like the shard's own file, so by version too.
        let path = upload.path.with_extension("v");
        let verdict = match fetch(backend, &upload.name, upload.len, &path).await {
            Err(e) => Err(e),
            Ok(Err(_)) => Ok(false),
            Ok(Ok(())) => {
                let keys = Arc::clone(keys);
                let (path2, stripe, index, len, mac) = (
                    path.clone(),
                    upload.stripe,
                    upload.index,
                    upload.len,
                    upload.mac,
                );
                tokio::task::spawn_blocking(move || -> Result<bool, PoolError> {
                    let mut file = std::fs::File::open(&path2).map_err(PoolError::Staging)?;
                    if verify_shard_object(&keys, stripe, index, &mut file).is_err() {
                        return Ok(false);
                    }
                    let mut trailer = [0u8; TRAILER_LEN];
                    file.seek(SeekFrom::Start(len - TRAILER_LEN as u64))
                        .and_then(|_| file.read_exact(&mut trailer))
                        .map_err(PoolError::Staging)?;
                    Ok(trailer == mac)
                })
                .await
                .map_err(|e| PoolError::Worker(e.to_string()))?
            }
        };
        remove_staging(&[path]).await;
        verdict
    }
}

fn stripe_uploads(
    identity: &VersionIdentity,
    stripe: u64,
    placements: &Placements,
    failed_hosts: &HashSet<HostId>,
    encoded: &[EncodedShard],
    paths: &[PathBuf],
) -> Result<Vec<Upload>, PoolError> {
    let expected_len = identity.object_len(stripe)?;
    let mut uploads = Vec::new();
    for (host, stripes) in placements {
        if failed_hosts.contains(host) {
            continue;
        }
        let accounts = stripes
            .get(stripe as usize)
            .ok_or_else(|| PoolError::Corrupt("placement lacks a stripe".into()))?;
        for (shard, &account) in encoded.iter().zip(accounts) {
            if shard.object_len != expected_len {
                return Err(PoolError::Corrupt("encoded object length differs".into()));
            }
            uploads.push(Upload {
                host: *host,
                stripe,
                index: shard.index,
                account,
                name: rows::object_name(identity, stripe, shard.index)?,
                path: paths[usize::from(shard.index.get())].clone(),
                len: shard.object_len,
                mac: shard.mac,
            });
        }
    }
    Ok(uploads)
}

/// Downloads a whole object into a new staging file. The outer error is a
/// local staging failure; the inner one is the backend's outcome.
pub(super) async fn fetch(
    backend: &dyn Backend,
    name: &ObjectName,
    len: u64,
    path: &Path,
) -> Result<Result<(), BackendError>, PoolError> {
    let mut file = tokio::fs::File::create_new(path)
        .await
        .map_err(PoolError::Staging)?;
    if let Err(e) = backend.get(name, 0..len, &mut file).await {
        return Ok(Err(e));
    }
    file.flush().await.map_err(PoolError::Staging)?;
    Ok(Ok(()))
}

/// Fails unless `body` has no bytes left.
async fn ensure_ended(body: Body<'_>, expected: u64) -> Result<(), PoolError> {
    let mut probe = [0u8; 1];
    match body.read(&mut probe).await.map_err(PoolError::Body)? {
        0 => Ok(()),
        _ => Err(PoolError::BodyTooLong { expected }),
    }
}

/// A blocking reader over chunks sent from the async side. It ends when the
/// sender is dropped.
struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.chunk.len() {
            match self.rx.blocking_recv() {
                Some(chunk) => {
                    self.chunk = chunk;
                    self.pos = 0;
                }
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.pos);
        buf[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}
