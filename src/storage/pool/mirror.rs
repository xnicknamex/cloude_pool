//! Mirror copies (ADR 0013 sections 3 and 4): a committed version gains the
//! shards one host is missing, all of them or a few.
//!
//! Encoding is deterministic, so every host's shard of a slot is the same
//! object. When at most k shards of a stripe are missing, identical ones are
//! copied from other hosts, each verified whole; otherwise, or if that
//! fails, the stripe is decoded through the verified read path and encoded
//! again. Either way a shard must equal, MAC for MAC, the copies recorded
//! for its slot before it is uploaded.
//!
//! The caller holds a running mirror job for the version and host
//! ([`MirrorClaim`]); the claim, the version, and the host's place in the
//! file's targets are checked again in every transaction that records an
//! effect, so a cancelled or stale job stops at its next stripe. A run that
//! does not finish deletes what it uploaded.
//!
//! A repair first downloads and checks every shard the host has on record.
//! Missing ones are recorded as absent; an invalid one is deleted only once
//! its replacement has been built and verified. A shard that cannot be
//! checked (its account is unavailable) is not missing: it stays.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{StreamExt, stream};
use sqlx::SqliteConnection;

use super::rows::{self, LiveShard, ShardRow, to_i64};
use super::write::{Outcome, Upload, fetch};
use super::{Pool, PoolError, ShardState, now_ms, remove_staging};
use crate::hosts::{AccountId, BackendError, HostId};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace::{self, FileVersionId, VersionState};
use crate::storage::format::{
    ShardIndex, TRAILER_LEN, VersionIdentity, VersionKeys, verify_shard_object,
};
use crate::storage::placement::{Blocked, StripeNeed, reserve_mirror_in};

pub(super) type Mac = [u8; TRAILER_LEN];

/// Plaintext buffered between the read of the source and the encoder.
const MIRROR_PIPE_BYTES: usize = 256 * 1024;

/// A running mirror job's hold on one attempt: shard rows of a committed
/// version can be planned, stored, and retired only under it (migrations
/// 0011 and 0012).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MirrorClaim {
    pub job: i64,
    /// Greater than 0; the attempt the job's row names while it runs.
    pub attempt: u32,
}

/// How a [`Pool::mirror`], [`Pool::repair`], [`Pool::retire`], or
/// [`Pool::relocate`] run ended.
/// Errors are local or metadata failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorOutcome {
    /// The host holds every shard of every stripe; for a removal, none.
    Complete,
    /// A repair left the host complete on record, but could not check
    /// every shard. The reason is for the owner.
    Unchecked(String),
    /// Not finished; try again later. The reason is for the owner.
    Blocked(String),
    /// The job lost its claim, the file was deleted, or the policy no
    /// longer asks for this.
    Stale(String),
}

/// Whether a job wants its host among the file's targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wants {
    Target,
    NoTarget,
}

/// The missing shards of one stripe and the accounts that will take them.
type Slots = BTreeMap<u64, Vec<(ShardIndex, AccountId)>>;

enum Plan {
    Stop(MirrorOutcome),
    Fill(VersionIdentity, Slots),
}

/// A verified shard object in staging.
pub(super) struct Produced {
    pub(super) index: ShardIndex,
    pub(super) path: PathBuf,
    pub(super) mac: Mac,
}

/// What a check of one stored object found.
pub(super) enum Checked {
    Good,
    /// Authoritatively absent (G1).
    Missing,
    Invalid,
    /// Not checked now, which says nothing about the object.
    Unknown(BackendError),
}

impl Pool {
    /// Completes `host`'s copy of `version` under `claim`: only shards the
    /// host does not have on record are uploaded. Objects of the version
    /// whose fate on the host is unknown, or whose delete was begun, are
    /// deleted first.
    pub async fn mirror(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
    ) -> Result<MirrorOutcome, PoolError> {
        let uncertain: Vec<LiveShard> = self
            .live_on_host(version, host)
            .await?
            .into_iter()
            .filter(|row| !row.counts())
            .collect();
        let failed = self.delete_shards(version, host, uncertain).await?;
        if !failed.is_empty() {
            return Ok(MirrorOutcome::Blocked(format!(
                "{} objects of an earlier attempt could not be deleted yet",
                failed.len()
            )));
        }
        let (identity, slots) = match self.plan_mirror(version, host, claim).await? {
            Plan::Stop(outcome) => return Ok(outcome),
            Plan::Fill(identity, slots) => (identity, slots),
        };
        let outcome = self
            .fill_slots(version, host, claim, &identity, &slots)
            .await;
        if !matches!(outcome, Ok(MirrorOutcome::Complete)) {
            // Best effort: what stays `planned` is deleted before the next
            // run, and what stays `stored` is a valid part of the copy.
            if let Ok(live) = self.live_on_host(version, host).await {
                let own = live
                    .into_iter()
                    .filter(|row| row.attempt == i64::from(claim.attempt))
                    .collect();
                let _ = self.delete_shards(version, host, own).await;
            }
        }
        outcome
    }

    /// [`Pool::mirror`] after checking every shard `host` has on record:
    /// missing and invalid ones are replaced, and nothing else is touched.
    pub async fn repair(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
    ) -> Result<MirrorOutcome, PoolError> {
        let unchecked = match self.check_copy(version, host, claim).await? {
            Ok(unchecked) => unchecked,
            Err(stop) => return Ok(stop),
        };
        Ok(
            match (self.mirror(version, host, claim).await?, unchecked) {
                (MirrorOutcome::Complete, Some(reason)) => MirrorOutcome::Unchecked(reason),
                (outcome, _) => outcome,
            },
        )
    }

    pub(super) async fn live_on_host(
        &self,
        version: FileVersionId,
        host: HostId,
    ) -> Result<Vec<LiveShard>, PoolError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| rows::live_on_host(conn, version, host).await,
        )
        .await
    }

    /// The keys of `version`, or `None` for a version without content.
    pub(super) async fn version_keys(
        &self,
        version: FileVersionId,
    ) -> Result<Option<Arc<VersionKeys>>, PoolError> {
        let pool_id = self.pool_id;
        let identity = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let v = namespace::file_version_in(conn, version).await?;
                rows::identity(conn, pool_id, version, v.size_bytes).await
            },
        )
        .await?;
        identity.map(|identity| self.keys_of(&identity)).transpose()
    }

    pub(super) fn keys_of(
        &self,
        identity: &VersionIdentity,
    ) -> Result<Arc<VersionKeys>, PoolError> {
        if identity.key_id() != self.keys.key_id {
            return Err(PoolError::KeyUnavailable(identity.key_id().get()));
        }
        Ok(Arc::new(VersionKeys::derive(
            &self.keys.data_key,
            identity,
        )?))
    }

    /// Checks the host's recorded shards. `Ok` holds why some could not be
    /// checked, if any; the inner error stops the run.
    async fn check_copy(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
    ) -> Result<Result<Option<String>, MirrorOutcome>, PoolError> {
        let Some(keys) = self.version_keys(version).await? else {
            return Ok(Ok(None));
        };
        let recorded: Vec<LiveShard> = self
            .live_on_host(version, host)
            .await?
            .into_iter()
            .filter(LiveShard::counts)
            .collect();
        let checks: Vec<Result<(LiveShard, Checked), PoolError>> = stream::iter(recorded)
            .map(|row| {
                let keys = Arc::clone(&keys);
                async move {
                    let checked = self.check_shard(&keys, &row).await?;
                    Ok((row, checked))
                }
            })
            .buffer_unordered(self.options.parallel_transfers)
            .collect()
            .await;
        let now = now_ms()?;
        let mut good = Vec::new();
        let (mut missing, mut invalid, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
        for check in checks {
            let (row, checked) = check?;
            match checked {
                Checked::Good => good.push(row),
                Checked::Missing => missing.push(row),
                Checked::Invalid => invalid.push(row),
                Checked::Unknown(e) => unknown.push(e),
            }
        }
        // An invalid object goes only once its replacement can be built.
        let mut stuck = None;
        let mut replaceable = Vec::new();
        let mut damaged = Vec::new();
        for row in invalid {
            let (stripe, index) = (row.shard.stripe, row.shard.index);
            match self.produce(version, host, &keys, stripe, &[index]).await? {
                Ok(produced) => {
                    remove_produced(&produced).await;
                    replaceable.push(row);
                }
                Err(reason) => {
                    stuck.get_or_insert(format!(
                        "stripe {stripe} shard {} is invalid and cannot be rebuilt now: {reason}",
                        index.get()
                    ));
                    damaged.push(row);
                }
            }
        }
        let stale = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                if let Some(reason) = check_claim(conn, version, host, claim, Wants::Target).await?
                {
                    return Ok::<_, PoolError>(Some(reason));
                }
                for row in &good {
                    rows::record_check(conn, version, host, row, None, now).await?;
                }
                for row in &damaged {
                    rows::record_check(conn, version, host, row, Some("invalid"), now).await?;
                }
                for row in &missing {
                    record_absent(conn, version, host, row).await?;
                }
                for row in &replaceable {
                    mark_retiring(conn, version, host, row).await?;
                }
                if stuck.is_none() {
                    // The rest is filling gaps: a retry need not download
                    // the whole copy again.
                    sqlx::query("UPDATE mirror_jobs SET kind = 'copy' WHERE id = ?")
                        .bind(claim.job)
                        .execute(&mut *conn)
                        .await?;
                }
                Ok(None)
            },
        )
        .await?;
        if let Some(reason) = stale {
            return Ok(Err(MirrorOutcome::Stale(reason)));
        }
        if let Some(reason) = stuck {
            return Ok(Err(MirrorOutcome::Blocked(reason)));
        }
        Ok(Ok(unknown.first().map(|e| {
            format!("{} shards could not be checked: {e}", unknown.len())
        })))
    }

    pub(super) async fn check_shard(
        &self,
        keys: &Arc<VersionKeys>,
        row: &LiveShard,
    ) -> Result<Checked, PoolError> {
        let path = self.staging_path("c");
        let checked = match self.fetch_verified(keys, &row.shard, path.clone()).await {
            Ok(Ok(mac)) if row.mac.as_deref() == Some(mac.as_slice()) => Ok(Checked::Good),
            Ok(Ok(_)) => Ok(Checked::Invalid),
            Ok(Err(BackendError::NotFound)) => Ok(Checked::Missing),
            Ok(Err(BackendError::Integrity(_) | BackendError::RangeNotSatisfiable { .. })) => {
                Ok(Checked::Invalid)
            }
            Ok(Err(e)) => Ok(Checked::Unknown(e)),
            Err(e) => Err(e),
        };
        remove_staging(&[path]).await;
        checked
    }

    /// Downloads a shard object to `path`, verifies all of it, and returns
    /// its MAC. An object that fails is [`BackendError::Integrity`].
    pub(super) async fn fetch_verified(
        &self,
        keys: &Arc<VersionKeys>,
        shard: &ShardRow,
        path: PathBuf,
    ) -> Result<Result<Mac, BackendError>, PoolError> {
        let Some(backend) = self.backends.get(shard.account) else {
            return Ok(Err(BackendError::Unavailable));
        };
        if let Err(e) = fetch(backend.as_ref(), &shard.name, shard.len, &path).await? {
            return Ok(Err(e));
        }
        let (keys, stripe, index) = (Arc::clone(keys), shard.stripe, shard.index);
        tokio::task::spawn_blocking(move || {
            let mut file = std::fs::File::open(&path).map_err(PoolError::Staging)?;
            if verify_shard_object(&keys, stripe, index, &mut file).is_err() {
                return Ok(Err(BackendError::Integrity("shard object")));
            }
            let mut mac = [0u8; TRAILER_LEN];
            file.seek(SeekFrom::End(-(TRAILER_LEN as i64)))
                .and_then(|_| file.read_exact(&mut mac))
                .map_err(PoolError::Staging)?;
            Ok(Ok(mac))
        })
        .await
        .map_err(|e| PoolError::Worker(e.to_string()))?
    }

    async fn plan_mirror(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
    ) -> Result<Plan, PoolError> {
        let now = now_ms()?;
        let (pool_id, policy) = (self.pool_id, self.options.placement);
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                if let Some(reason) = check_claim(conn, version, host, claim, Wants::Target).await?
                {
                    return Ok(Plan::Stop(MirrorOutcome::Stale(reason)));
                }
                let v = namespace::file_version_in(conn, version).await?;
                let Some(identity) = rows::identity(conn, pool_id, version, v.size_bytes).await?
                else {
                    // An empty version has no shards: every host has it.
                    return Ok(Plan::Stop(MirrorOutcome::Complete));
                };
                let mut held: BTreeMap<u64, Vec<(u8, AccountId)>> = BTreeMap::new();
                let lost = rows::lost_accounts(conn).await?;
                for row in rows::live_on_host(conn, version, host).await? {
                    if !row.counts() {
                        if row.retiring && lost.contains(&row.shard.account) {
                            continue;
                        }
                        return Ok(Plan::Stop(MirrorOutcome::Blocked(
                            "the host holds shards of unknown state".into(),
                        )));
                    }
                    held.entry(row.shard.stripe)
                        .or_default()
                        .push((row.shard.index.get(), row.shard.account));
                }
                let total = identity.profile().total_shards();
                let mut missing: Vec<Vec<u8>> = Vec::new();
                let mut needs = Vec::new();
                for stripe in 0..identity.stripe_count() {
                    let have = held.remove(&stripe).unwrap_or_default();
                    let indexes: Vec<u8> = (0..total)
                        .filter(|index| !have.iter().any(|(held, _)| held == index))
                        .collect();
                    if indexes.is_empty() {
                        continue;
                    }
                    needs.push(StripeNeed {
                        stripe,
                        object_len: identity.object_len(stripe)?,
                        count: indexes.len(),
                        taken: have.into_iter().map(|(_, account)| account).collect(),
                    });
                    missing.push(indexes);
                }
                if needs.is_empty() {
                    return Ok(Plan::Stop(MirrorOutcome::Complete));
                }
                let stripes: Vec<u64> = needs.iter().map(|need| need.stripe).collect();
                let whole = stripes.len() as u64 == identity.stripe_count()
                    && needs.iter().all(|need| need.taken.is_empty());
                let unavailable = self.unavailable_on(conn, host).await?;
                let placement = match reserve_mirror_in(
                    conn,
                    version,
                    &identity,
                    host,
                    (!whole).then_some(needs),
                    &unavailable,
                    policy,
                    now,
                )
                .await?
                {
                    Ok(placement) => placement,
                    Err(blocked) => {
                        return Ok(Plan::Stop(MirrorOutcome::Blocked(describe(&blocked))));
                    }
                };
                let mut slots = Slots::new();
                for ((stripe, indexes), accounts) in
                    stripes.into_iter().zip(missing).zip(placement.stripes)
                {
                    for (index, account) in indexes.into_iter().zip(accounts) {
                        let index = ShardIndex::new(index);
                        insert_attempt(
                            conn,
                            &identity,
                            host,
                            stripe,
                            index,
                            account,
                            claim.attempt,
                        )
                        .await?;
                        slots.entry(stripe).or_default().push((index, account));
                    }
                }
                Ok(Plan::Fill(identity, slots))
            },
        )
        .await
    }

    /// The accounts of `host` that get no new data now.
    pub(crate) async fn unavailable_on(
        &self,
        conn: &mut SqliteConnection,
        host: HostId,
    ) -> Result<HashSet<AccountId>, sqlx::Error> {
        let mut unavailable: HashSet<AccountId> =
            self.backends.unconfirmed(conn).await?.into_iter().collect();
        let accounts: Vec<i64> = sqlx::query_scalar("SELECT id FROM accounts WHERE host_id = ?")
            .bind(host.get())
            .fetch_all(&mut *conn)
            .await?;
        unavailable.extend(
            accounts
                .into_iter()
                .map(AccountId::new)
                .filter(|&id| !self.backends.writable(id)),
        );
        Ok(unavailable)
    }

    /// Stripe by stripe, builds, uploads, and records the planned shards.
    /// Stops at the first failed one.
    async fn fill_slots(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
        identity: &VersionIdentity,
        slots: &Slots,
    ) -> Result<MirrorOutcome, PoolError> {
        let keys = self.keys_of(identity)?;
        for (&stripe, wanted) in slots {
            let indexes: Vec<ShardIndex> = wanted.iter().map(|(index, _)| *index).collect();
            let produced = match self.produce(version, host, &keys, stripe, &indexes).await? {
                Ok(produced) => produced,
                Err(reason) => return Ok(MirrorOutcome::Blocked(reason)),
            };
            let mut uploads = Vec::with_capacity(produced.len());
            for (shard, &(_, account)) in produced.iter().zip(wanted) {
                uploads.push(Upload {
                    host,
                    stripe,
                    index: shard.index,
                    account,
                    name: rows::object_name(identity, stripe, shard.index)?,
                    path: shard.path.clone(),
                    len: identity.object_len(stripe)?,
                    mac: shard.mac,
                });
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
            remove_produced(&produced).await;
            let results: Vec<(Upload, Outcome)> = results.into_iter().collect::<Result<_, _>>()?;
            let stop = in_transaction(
                &self.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| {
                    if let Some(reason) =
                        check_claim(conn, version, host, claim, Wants::Target).await?
                    {
                        return Ok(Some(MirrorOutcome::Stale(reason)));
                    }
                    record_uploads(conn, version, claim.attempt, &results).await
                },
            )
            .await?;
            if let Some(stop) = stop {
                return Ok(stop);
            }
        }
        let complete = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                host_is_complete(conn, version, host, identity).await
            },
        )
        .await?;
        if !complete {
            return Err(PoolError::Corrupt(format!(
                "mirror of version {} to host {} stored every shard but is incomplete",
                version.get(),
                host.get()
            )));
        }
        Ok(MirrorOutcome::Complete)
    }

    /// Builds verified shard objects `indexes` of `stripe` in staging, in
    /// that order, never from `host`'s own copy of them. The inner error
    /// says why they cannot be built now.
    pub(super) async fn produce(
        &self,
        version: FileVersionId,
        host: HostId,
        keys: &Arc<VersionKeys>,
        stripe: u64,
        indexes: &[ShardIndex],
    ) -> Result<Result<Vec<Produced>, String>, PoolError> {
        // Copying costs one download per shard, rebuilding k in all.
        if indexes.len() <= usize::from(keys.identity().profile().data_shards())
            && let Some(copied) = self
                .copy_shards(version, host, keys, stripe, indexes)
                .await?
        {
            return Ok(Ok(copied));
        }
        self.rebuild_shards(version, keys, stripe, indexes).await
    }

    /// Identical verified shards from other hosts, or `None` if not every
    /// index has one.
    async fn copy_shards(
        &self,
        version: FileVersionId,
        host: HostId,
        keys: &Arc<VersionKeys>,
        stripe: u64,
        indexes: &[ShardIndex],
    ) -> Result<Option<Vec<Produced>>, PoolError> {
        let sources = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                rows::stored_shards(conn, version, stripe..=stripe).await
            },
        )
        .await?;
        let recorded = self.recorded_macs(version, stripe).await?;
        let mut produced: Vec<Produced> = Vec::with_capacity(indexes.len());
        for &index in indexes {
            let mut found = None;
            for source in sources
                .iter()
                .filter(|s| s.index == index && s.host != host)
            {
                let path = self.staging_path(&format!("{}-m", version.get()));
                match self.fetch_verified(keys, source, path.clone()).await {
                    Ok(Ok(mac)) if matches_record(&recorded, index, &mac) => {
                        found = Some(Produced { index, path, mac });
                        break;
                    }
                    Ok(_) => remove_staging(&[path]).await,
                    Err(e) => {
                        remove_staging(&[path]).await;
                        remove_produced(&produced).await;
                        return Err(e);
                    }
                }
            }
            match found {
                Some(shard) => produced.push(shard),
                None => {
                    remove_produced(&produced).await;
                    return Ok(None);
                }
            }
        }
        Ok(Some(produced))
    }

    /// Decodes the stripe through the verified read path and encodes it
    /// again.
    async fn rebuild_shards(
        &self,
        version: FileVersionId,
        keys: &Arc<VersionKeys>,
        stripe: u64,
        indexes: &[ShardIndex],
    ) -> Result<Result<Vec<Produced>, String>, PoolError> {
        let identity = keys.identity();
        let plain = identity.stripe_plaintext_range(stripe)?;
        let kind = format!("{}-m", version.get());
        let paths: Vec<PathBuf> = (0..identity.profile().total_shards())
            .map(|_| self.staging_path(&kind))
            .collect();
        let (sink, mut body) = tokio::io::duplex(MIRROR_PIPE_BYTES);
        let range = plain.clone();
        let read = async move {
            // Dropping the sink ends the body: a failed read makes it short.
            let mut sink = sink;
            self.read(version, range, &mut sink).await
        };
        let encode = async {
            let encoded = self
                .encode(
                    Arc::clone(keys),
                    stripe,
                    plain,
                    identity.plaintext_len(),
                    paths.clone(),
                    &mut body,
                )
                .await;
            // A read still sending into a stopped encoder must end.
            drop(body);
            encoded
        };
        let encoded = match tokio::join!(read, encode) {
            (_, Ok(encoded)) => encoded,
            (read, Err(e)) => {
                remove_staging(&paths).await;
                return match read {
                    // The read failure is the cause; the encoder saw a
                    // short body.
                    Err(cause) if !matches!(cause, PoolError::Sink(_)) => {
                        Ok(Err(format!("reading the source: {cause}")))
                    }
                    _ => Err(e),
                };
            }
        };
        let recorded = match self.recorded_macs(version, stripe).await {
            Ok(recorded) => recorded,
            Err(e) => {
                remove_staging(&paths).await;
                return Err(e);
            }
        };
        // Encoding is deterministic: a shard that differs from a recorded
        // copy of its slot means a wrong key or a defect, never a copy.
        if let Some(shard) = encoded
            .iter()
            .find(|shard| !matches_record(&recorded, shard.index, &shard.mac))
        {
            remove_staging(&paths).await;
            return Ok(Err(format!(
                "stripe {stripe} shard {} encodes differently from its recorded copy",
                shard.index.get()
            )));
        }
        let mut produced = Vec::with_capacity(indexes.len());
        let mut unused = Vec::new();
        for (shard, path) in encoded.iter().zip(paths) {
            if indexes.contains(&shard.index) {
                produced.push(Produced {
                    index: shard.index,
                    path,
                    mac: shard.mac,
                });
            } else {
                unused.push(path);
            }
        }
        remove_staging(&unused).await;
        Ok(Ok(produced))
    }

    async fn recorded_macs(
        &self,
        version: FileVersionId,
        stripe: u64,
    ) -> Result<HashMap<u8, Vec<Mac>>, PoolError> {
        let rows: Vec<(i64, Vec<u8>)> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok::<_, PoolError>(
                    sqlx::query_as(
                        "SELECT shard_index, mac FROM shard_objects \
                         WHERE version_id = ? AND stripe = ? AND state = 'stored'",
                    )
                    .bind(version.get())
                    .bind(to_i64(stripe)?)
                    .fetch_all(&mut *conn)
                    .await?,
                )
            },
        )
        .await?;
        let mut macs: HashMap<u8, Vec<Mac>> = HashMap::new();
        for (index, mac) in rows {
            let index =
                u8::try_from(index).map_err(|_| PoolError::Corrupt(format!("index {index}")))?;
            let mac: Mac = mac
                .try_into()
                .map_err(|_| PoolError::Corrupt("stored MAC length".into()))?;
            macs.entry(index).or_default().push(mac);
        }
        Ok(macs)
    }

    /// Deletes the objects of `shards` on `host` and records the confirmed
    /// ones as absent. Returns the shards that may still exist, and why;
    /// those on an account declared lost are left as they are and not
    /// returned, since waiting for them would never end.
    pub(super) async fn delete_shards(
        &self,
        version: FileVersionId,
        host: HostId,
        shards: Vec<LiveShard>,
    ) -> Result<Vec<(LiveShard, BackendError)>, PoolError> {
        if shards.is_empty() {
            return Ok(Vec::new());
        }
        let lost = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| rows::lost_accounts(conn).await,
        )
        .await?;
        let shards = shards
            .into_iter()
            .filter(|row| !lost.contains(&row.shard.account));
        let outcomes: Vec<(LiveShard, Result<(), BackendError>)> = stream::iter(shards)
            .map(|row| async move {
                let outcome = match self.backends.get(row.shard.account) {
                    Some(backend) => match backend.delete(&row.shard.name).await {
                        Err(BackendError::NotFound) => Ok(()),
                        other => other,
                    },
                    None => Err(BackendError::Unavailable),
                };
                (row, outcome)
            })
            .buffer_unordered(self.options.parallel_transfers)
            .collect()
            .await;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                for (row, _) in outcomes.iter().filter(|(_, outcome)| outcome.is_ok()) {
                    record_absent(conn, version, host, row).await?;
                }
                rows::settle_planned(conn, version).await
            },
        )
        .await?;
        Ok(outcomes
            .into_iter()
            .filter_map(|(row, outcome)| outcome.err().map(|e| (row, e)))
            .collect())
    }
}

/// Plans one shard for the running job's `attempt`.
pub(super) async fn insert_attempt(
    conn: &mut SqliteConnection,
    identity: &VersionIdentity,
    host: HostId,
    stripe: u64,
    index: ShardIndex,
    account: AccountId,
    attempt: u32,
) -> Result<(), PoolError> {
    sqlx::query(
        "INSERT INTO shard_objects (version_id, host_id, stripe, shard_index, account_id, \
         object_name, object_len, state, attempt) VALUES (?, ?, ?, ?, ?, ?, ?, 'planned', ?)",
    )
    .bind(to_i64(identity.version_id())?)
    .bind(host.get())
    .bind(to_i64(stripe)?)
    .bind(i64::from(index.get()))
    .bind(account.get())
    .bind(rows::object_name(identity, stripe, index)?.as_str())
    .bind(to_i64(identity.object_len(stripe)?)?)
    .bind(i64::from(attempt))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Whether `mac` equals every recorded copy of its slot in the stripe.
fn matches_record(recorded: &HashMap<u8, Vec<Mac>>, index: ShardIndex, mac: &Mac) -> bool {
    recorded
        .get(&index.get())
        .is_none_or(|macs| macs.iter().all(|m| m == mac))
}

pub(super) async fn remove_produced(produced: &[Produced]) {
    let paths: Vec<PathBuf> = produced.iter().map(|p| p.path.clone()).collect();
    remove_staging(&paths).await;
}

/// Why `claim` may no longer act on `version` at `host`, if so.
pub(super) async fn check_claim(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    claim: MirrorClaim,
    wants: Wants,
) -> Result<Option<String>, PoolError> {
    let held: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM mirror_jobs WHERE id = ? AND version_id = ? AND host_id = ? \
         AND state = 'running' AND attempt = ? AND (kind = 'remove') = ?",
    )
    .bind(claim.job)
    .bind(version.get())
    .bind(host.get())
    .bind(i64::from(claim.attempt))
    .bind(wants == Wants::NoTarget)
    .fetch_optional(&mut *conn)
    .await?;
    if held.is_none() {
        return Ok(Some("the job no longer holds this attempt".into()));
    }
    let v = namespace::file_version_in(conn, version).await?;
    let Some(node) = v.node_id.filter(|_| v.state == VersionState::Committed) else {
        return Ok(Some("the version is not committed".into()));
    };
    let deleted: Option<i64> = sqlx::query_scalar("SELECT deleted_at_ms FROM nodes WHERE id = ?")
        .bind(node.get())
        .fetch_one(&mut *conn)
        .await?;
    if deleted.is_some() {
        return Ok(Some("the file was deleted".into()));
    }
    let target = namespace::effective_targets(conn, node.get())
        .await?
        .contains(&host);
    Ok(match (wants, target) {
        (Wants::Target, false) => Some("the host is no longer a target of the file".into()),
        (Wants::NoTarget, true) => Some("the host is a target of the file again".into()),
        _ => None,
    })
}

async fn host_is_complete(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    identity: &VersionIdentity,
) -> Result<bool, PoolError> {
    let stored: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM shard_objects \
         WHERE version_id = ? AND host_id = ? AND state = 'stored' AND retiring = 0",
    )
    .bind(version.get())
    .bind(host.get())
    .fetch_one(&mut *conn)
    .await?;
    let expected = identity.stripe_count() * u64::from(identity.profile().total_shards());
    Ok(u64::try_from(stored).ok() == Some(expected))
}

/// Records one stripe's uploads: stored shards become observed usage in the
/// same transaction. Returns the outcome that stops the run, if one failed.
pub(super) async fn record_uploads(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    attempt: u32,
    results: &[(Upload, Outcome)],
) -> Result<Option<MirrorOutcome>, PoolError> {
    let mut failed: Option<String> = None;
    for (upload, outcome) in results {
        let (state, mac) = match outcome {
            Outcome::Stored => (ShardState::Stored, Some(&upload.mac)),
            Outcome::Unknown(error) => {
                failed.get_or_insert_with(|| failure(upload, error.as_ref()));
                continue;
            }
            Outcome::Absent(error) => {
                failed.get_or_insert_with(|| failure(upload, error.as_ref()));
                (ShardState::Absent, None)
            }
        };
        set_attempt_state(conn, version, upload, attempt, state, mac).await?;
        if state == ShardState::Stored {
            rows::count_usage(conn, upload.account, upload.len, true).await?;
        }
    }
    rows::settle_planned(conn, version).await?;
    Ok(failed.map(MirrorOutcome::Blocked))
}

async fn set_attempt_state(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    upload: &Upload,
    attempt: u32,
    state: ShardState,
    mac: Option<&Mac>,
) -> Result<(), PoolError> {
    let changed = sqlx::query(
        "UPDATE shard_objects SET state = ?, mac = COALESCE(?, mac) \
         WHERE version_id = ? AND host_id = ? AND stripe = ? AND shard_index = ? \
         AND attempt = ? AND state = 'planned'",
    )
    .bind(state.as_sql())
    .bind(mac.map(|m| m.as_slice()))
    .bind(version.get())
    .bind(upload.host.get())
    .bind(to_i64(upload.stripe)?)
    .bind(i64::from(upload.index.get()))
    .bind(i64::from(attempt))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if changed == 1 {
        Ok(())
    } else {
        Err(PoolError::Corrupt(format!(
            "mirror row v{} h{} s{} i{} a{attempt} is not planned",
            version.get(),
            upload.host.get(),
            upload.stripe,
            upload.index.get()
        )))
    }
}

/// Records that `row`'s object does not exist, and takes a stored one off
/// its account's observed usage.
async fn record_absent(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    row: &LiveShard,
) -> Result<(), PoolError> {
    let changed = sqlx::query(
        "UPDATE shard_objects SET state = 'absent' WHERE version_id = ? AND host_id = ? \
         AND stripe = ? AND shard_index = ? AND attempt = ? AND state <> 'absent'",
    )
    .bind(version.get())
    .bind(host.get())
    .bind(to_i64(row.shard.stripe)?)
    .bind(i64::from(row.shard.index.get()))
    .bind(row.attempt)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if changed == 1 && row.stored {
        rows::count_usage(conn, row.shard.account, row.shard.len, false).await?;
    }
    Ok(())
}

/// Takes `row` out of the host's copy before its delete is sent.
pub(super) async fn mark_retiring(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    row: &LiveShard,
) -> Result<(), PoolError> {
    sqlx::query(
        "UPDATE shard_objects SET retiring = 1 WHERE version_id = ? AND host_id = ? \
         AND stripe = ? AND shard_index = ? AND attempt = ? AND state <> 'absent'",
    )
    .bind(version.get())
    .bind(host.get())
    .bind(to_i64(row.shard.stripe)?)
    .bind(i64::from(row.shard.index.get()))
    .bind(row.attempt)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn failure(upload: &Upload, error: Option<&BackendError>) -> String {
    let what = match error {
        Some(e) => e.to_string(),
        None => "no reply".into(),
    };
    format!(
        "upload of stripe {} shard {} to account {} failed: {what}",
        upload.stripe,
        upload.index.get(),
        upload.account.get()
    )
}

pub(super) fn describe(blocked: &Blocked) -> String {
    match blocked {
        Blocked::TooFewEligibleAccounts { needed, eligible } => format!(
            "the host has {eligible} usable accounts; this file needs {needed} on distinct accounts"
        ),
        Blocked::InsufficientCapacity {
            stripe,
            needed,
            fitting,
        } => format!(
            "only {fitting} accounts of the host have room for stripe {stripe}; {needed} are needed"
        ),
    }
}
