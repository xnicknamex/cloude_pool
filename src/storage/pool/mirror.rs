//! Mirror copies (M5-2, ADR 0013 section 3): a committed version gains a
//! complete copy on one more host.
//!
//! Encoding is deterministic, so the copy decodes each stripe through the
//! verified read path and encodes it again: every shard it produces must
//! equal, MAC for MAC, the copies already recorded for its slot, and only
//! then is it uploaded. The caller holds a running mirror job for the
//! version and host ([`MirrorClaim`]); the claim, the version, and the
//! host's place in the file's targets are checked again in every
//! transaction that records an effect, so a cancelled or stale job stops
//! at its next stripe. A run that does not finish deletes what it uploaded.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{StreamExt, stream};
use sqlx::SqliteConnection;

use super::rows::{self, to_i64};
use super::write::{Outcome, Upload};
use super::{Pool, PoolError, ShardState, now_ms, remove_staging};
use crate::hosts::{AccountId, BackendError, HostId};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace::{self, FileVersionId, VersionState};
use crate::storage::format::{ShardIndex, TRAILER_LEN, VersionIdentity, VersionKeys};
use crate::storage::placement::{Blocked, reserve_mirror_in};

/// A mirror row that may exist: stripe, index, account, attempt, object.
type LiveRow = (i64, i64, i64, i64, String);

/// Plaintext buffered between the read of the source and the encoder.
const MIRROR_PIPE_BYTES: usize = 256 * 1024;

/// A running mirror job's hold on one attempt: shard rows of a committed
/// version can be planned and stored only under it (migration 0011).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MirrorClaim {
    pub job: i64,
    /// Greater than 0; the attempt the job's row names while it runs.
    pub attempt: u32,
}

/// How a [`Pool::mirror`] run ended. Errors are local or metadata failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorOutcome {
    /// The host holds every shard of every stripe.
    Complete,
    /// Nothing is left of this run; try again later. The reason is for the
    /// owner.
    Blocked(String),
    /// The job lost its claim, the file was deleted, or the host is no
    /// longer one of its targets; nothing is left of this run.
    Stale(String),
}

enum Plan {
    Complete,
    Blocked(String),
    Stale(String),
    Copy(VersionIdentity, Vec<Vec<AccountId>>),
}

impl Pool {
    /// Copies `version` to `host` under `claim`. A host that is already
    /// complete is [`MirrorOutcome::Complete`] at once. Shards of the
    /// version that may exist on the host from an earlier run are deleted
    /// first; a host holding a partial copy from the version's own write is
    /// left for repair.
    pub async fn mirror(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
    ) -> Result<MirrorOutcome, PoolError> {
        let remaining = self.clean_mirror_rows(version, host).await?;
        if remaining > 0 {
            return Ok(MirrorOutcome::Blocked(format!(
                "{remaining} objects of an earlier attempt could not be deleted yet"
            )));
        }
        let (identity, stripes) = match self.plan_mirror(version, host, claim).await? {
            Plan::Complete => return Ok(MirrorOutcome::Complete),
            Plan::Blocked(reason) => return Ok(MirrorOutcome::Blocked(reason)),
            Plan::Stale(reason) => return Ok(MirrorOutcome::Stale(reason)),
            Plan::Copy(identity, stripes) => (identity, stripes),
        };
        let outcome = self
            .mirror_stripes(version, host, claim, &identity, &stripes)
            .await;
        if !matches!(outcome, Ok(MirrorOutcome::Complete)) {
            // Best effort here; what remains is deleted before the next run.
            let _ = self.clean_mirror_rows(version, host).await;
        }
        outcome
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
                if let Some(reason) = check_claim(conn, version, host, claim).await? {
                    return Ok(Plan::Stale(reason));
                }
                let v = namespace::file_version_in(conn, version).await?;
                let Some(identity) = rows::identity(conn, pool_id, version, v.size_bytes).await?
                else {
                    // An empty version has no shards: every host has it.
                    return Ok(Plan::Complete);
                };
                if host_is_complete(conn, version, host, &identity).await? {
                    return Ok(Plan::Complete);
                }
                let live: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM shard_objects \
                     WHERE version_id = ? AND host_id = ? AND state <> 'absent'",
                )
                .bind(version.get())
                .bind(host.get())
                .fetch_one(&mut *conn)
                .await?;
                if live > 0 {
                    return Ok(Plan::Blocked(format!(
                        "the host holds {live} shards of a partial copy; repair it first"
                    )));
                }
                let mut unavailable: HashSet<AccountId> =
                    self.backends.unconfirmed(conn).await?.into_iter().collect();
                let accounts: Vec<i64> =
                    sqlx::query_scalar("SELECT id FROM accounts WHERE host_id = ?")
                        .bind(host.get())
                        .fetch_all(&mut *conn)
                        .await?;
                unavailable.extend(
                    accounts
                        .into_iter()
                        .map(AccountId::new)
                        .filter(|&id| self.backends.get(id).is_none()),
                );
                let plan =
                    reserve_mirror_in(conn, version, &identity, host, &unavailable, policy, now)
                        .await?;
                let placement = match plan.outcome {
                    Ok(placement) => placement,
                    Err(blocked) => return Ok(Plan::Blocked(describe(&blocked))),
                };
                for (stripe, accounts) in placement.stripes.iter().enumerate() {
                    for (index, &account) in accounts.iter().enumerate() {
                        let index = u8::try_from(index)
                            .map_err(|_| PoolError::Corrupt("shard index".into()))?;
                        sqlx::query(
                            "INSERT INTO shard_objects (version_id, host_id, stripe, \
                             shard_index, account_id, object_name, object_len, state, attempt) \
                             VALUES (?, ?, ?, ?, ?, ?, ?, 'planned', ?)",
                        )
                        .bind(version.get())
                        .bind(host.get())
                        .bind(to_i64(stripe as u64)?)
                        .bind(i64::from(index))
                        .bind(account.get())
                        .bind(
                            rows::object_name(&identity, stripe as u64, ShardIndex::new(index))?
                                .as_str(),
                        )
                        .bind(to_i64(identity.object_len(stripe as u64)?)?)
                        .bind(i64::from(claim.attempt))
                        .execute(&mut *conn)
                        .await?;
                    }
                }
                Ok(Plan::Copy(identity, placement.stripes))
            },
        )
        .await
    }

    /// Reads the version once and, stripe by stripe, encodes, checks,
    /// uploads, and records. Stops at the first failed shard.
    async fn mirror_stripes(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
        identity: &VersionIdentity,
        stripes: &[Vec<AccountId>],
    ) -> Result<MirrorOutcome, PoolError> {
        let size = identity.plaintext_len();
        let keys = Arc::new(VersionKeys::derive(&self.keys.data_key, identity)?);
        let (sink, body) = tokio::io::duplex(MIRROR_PIPE_BYTES);
        let read = async move {
            let mut sink = sink;
            let result = self.read(version, 0..size, &mut sink).await;
            // Closing the pipe ends the body: a failed read makes it short.
            drop(sink);
            result
        };
        let copy = async move {
            let mut body = body;
            let mut outcome = Ok(MirrorOutcome::Complete);
            for stripe in 0..identity.stripe_count() {
                let step = self
                    .mirror_stripe(
                        version, host, claim, identity, &keys, stripe, stripes, &mut body,
                    )
                    .await;
                match step {
                    Ok(None) => {}
                    Ok(Some(stop)) => {
                        outcome = Ok(stop);
                        break;
                    }
                    Err(e) => {
                        outcome = Err(e);
                        break;
                    }
                }
            }
            // A read still sending into a stopped copy gets a broken pipe.
            drop(body);
            outcome
        };
        match tokio::join!(read, copy) {
            (_, Ok(MirrorOutcome::Complete)) => Ok(MirrorOutcome::Complete),
            (_, Ok(stop)) => Ok(stop),
            // The read failure is the cause; the copy saw a short body.
            (Err(e), Err(_)) if !matches!(e, PoolError::Sink(_)) => {
                Ok(MirrorOutcome::Blocked(format!("reading the source: {e}")))
            }
            (_, Err(e)) => Err(e),
        }
    }

    /// One stripe: `None` to go on, or why the run stops.
    #[allow(clippy::too_many_arguments)]
    async fn mirror_stripe(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
        identity: &VersionIdentity,
        keys: &Arc<VersionKeys>,
        stripe: u64,
        stripes: &[Vec<AccountId>],
        body: &mut tokio::io::DuplexStream,
    ) -> Result<Option<MirrorOutcome>, PoolError> {
        let shards = usize::from(identity.profile().total_shards());
        let plain = identity.stripe_plaintext_range(stripe)?;
        let kind = format!("{}-m", version.get());
        let paths: Vec<PathBuf> = (0..shards).map(|_| self.staging_path(&kind)).collect();
        let encoded = self
            .encode(
                Arc::clone(keys),
                stripe,
                plain,
                identity.plaintext_len(),
                paths.clone(),
                body,
            )
            .await;
        let encoded = match encoded {
            Ok(encoded) => encoded,
            Err(e) => {
                remove_staging(&paths).await;
                return Err(e);
            }
        };
        // Encoding is deterministic: a shard that differs from a recorded
        // copy of its slot means a wrong key or a defect, never a copy.
        let recorded = self.recorded_macs(version, stripe).await;
        let recorded = match recorded {
            Ok(recorded) => recorded,
            Err(e) => {
                remove_staging(&paths).await;
                return Err(e);
            }
        };
        if let Some(shard) = encoded.iter().find(|shard| {
            recorded
                .get(&shard.index.get())
                .is_some_and(|macs| macs.iter().any(|mac| *mac != shard.mac))
        }) {
            remove_staging(&paths).await;
            return Ok(Some(MirrorOutcome::Blocked(format!(
                "stripe {stripe} shard {} encodes differently from its recorded copy",
                shard.index.get()
            ))));
        }
        let accounts = stripes
            .get(stripe as usize)
            .ok_or_else(|| PoolError::Corrupt("mirror plan lacks a stripe".into()))?;
        let mut uploads = Vec::with_capacity(shards);
        for (shard, &account) in encoded.iter().zip(accounts) {
            uploads.push(Upload {
                host,
                stripe,
                index: shard.index,
                account,
                name: rows::object_name(identity, stripe, shard.index)?,
                path: paths[usize::from(shard.index.get())].clone(),
                len: shard.object_len,
                mac: shard.mac,
            });
        }
        let results: Vec<Result<(Upload, Outcome), PoolError>> = stream::iter(uploads)
            .map(|upload| async move {
                let outcome = self.put_shard(keys, &upload).await?;
                Ok((upload, outcome))
            })
            .buffer_unordered(self.options.parallel_transfers)
            .collect()
            .await;
        remove_staging(&paths).await;
        let results: Vec<(Upload, Outcome)> = results.into_iter().collect::<Result<_, _>>()?;
        let last = stripe + 1 == identity.stripe_count();
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                if let Some(reason) = check_claim(conn, version, host, claim).await? {
                    return Ok(Some(MirrorOutcome::Stale(reason)));
                }
                let mut failed: Option<String> = None;
                for (upload, outcome) in &results {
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
                    set_attempt_state(conn, version, upload, claim.attempt, state, mac).await?;
                }
                if let Some(reason) = failed {
                    return Ok(Some(MirrorOutcome::Blocked(reason)));
                }
                if last {
                    if !host_is_complete(conn, version, host, identity).await? {
                        return Err(PoolError::Corrupt(format!(
                            "mirror of version {} to host {} stored every stripe but is incomplete",
                            version.get(),
                            host.get()
                        )));
                    }
                    settle_mirror(conn, version, host, claim.attempt).await?;
                }
                Ok(None)
            },
        )
        .await
    }

    async fn recorded_macs(
        &self,
        version: FileVersionId,
        stripe: u64,
    ) -> Result<HashMap<u8, Vec<[u8; TRAILER_LEN]>>, PoolError> {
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
        let mut macs: HashMap<u8, Vec<[u8; TRAILER_LEN]>> = HashMap::new();
        for (index, mac) in rows {
            let index =
                u8::try_from(index).map_err(|_| PoolError::Corrupt(format!("index {index}")))?;
            let mac: [u8; TRAILER_LEN] = mac
                .try_into()
                .map_err(|_| PoolError::Corrupt("stored MAC length".into()))?;
            macs.entry(index).or_default().push(mac);
        }
        Ok(macs)
    }

    /// Deletes the objects of mirror attempts on `host` that may exist while
    /// the host is not complete, and marks their rows absent. Returns how
    /// many could not be deleted now. A complete host is left alone: its
    /// rows are its copy.
    async fn clean_mirror_rows(
        &self,
        version: FileVersionId,
        host: HostId,
    ) -> Result<u64, PoolError> {
        let pool_id = self.pool_id;
        let live: Vec<LiveRow> = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let v = namespace::file_version_in(conn, version).await?;
                if let Some(identity) = rows::identity(conn, pool_id, version, v.size_bytes).await?
                    && host_is_complete(conn, version, host, &identity).await?
                {
                    return Ok::<_, PoolError>(Vec::new());
                }
                Ok(sqlx::query_as(
                    "SELECT stripe, shard_index, account_id, attempt, object_name \
                     FROM shard_objects WHERE version_id = ? AND host_id = ? \
                     AND attempt > 0 AND state <> 'absent'",
                )
                .bind(version.get())
                .bind(host.get())
                .fetch_all(&mut *conn)
                .await?)
            },
        )
        .await?;
        if live.is_empty() {
            return Ok(0);
        }
        let outcomes: Vec<(LiveRow, bool)> = stream::iter(live)
            .map(|row| async move {
                let removed = match (
                    self.backends.get(AccountId::new(row.2)),
                    crate::hosts::ObjectName::new(row.4.clone()),
                ) {
                    (Some(backend), Ok(name)) => matches!(
                        backend.delete(&name).await,
                        Ok(()) | Err(BackendError::NotFound)
                    ),
                    _ => false,
                };
                (row, removed)
            })
            .buffer_unordered(self.options.parallel_transfers)
            .collect()
            .await;
        let remaining = outcomes.iter().filter(|(_, removed)| !removed).count() as u64;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                for ((stripe, index, _, attempt, _), removed) in &outcomes {
                    if *removed {
                        sqlx::query(
                            "UPDATE shard_objects SET state = 'absent' WHERE version_id = ? \
                             AND host_id = ? AND stripe = ? AND shard_index = ? AND attempt = ? \
                             AND state <> 'absent'",
                        )
                        .bind(version.get())
                        .bind(host.get())
                        .bind(stripe)
                        .bind(index)
                        .bind(attempt)
                        .execute(&mut *conn)
                        .await?;
                    }
                }
                // Reservations follow the objects that may still exist.
                sqlx::query(
                    "DELETE FROM capacity_reservations WHERE version_id = ? \
                     AND account_id IN (SELECT id FROM accounts WHERE host_id = ?) \
                     AND account_id NOT IN (SELECT account_id FROM shard_objects \
                         WHERE version_id = ? AND host_id = ? AND state <> 'absent')",
                )
                .bind(version.get())
                .bind(host.get())
                .bind(version.get())
                .bind(host.get())
                .execute(&mut *conn)
                .await?;
                Ok::<_, PoolError>(())
            },
        )
        .await?;
        Ok(remaining)
    }
}

/// Why `claim` may no longer act on `version` at `host`, if so.
async fn check_claim(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    claim: MirrorClaim,
) -> Result<Option<String>, PoolError> {
    let job: Option<(i64, i64, String, i64)> =
        sqlx::query_as("SELECT version_id, host_id, state, attempt FROM mirror_jobs WHERE id = ?")
            .bind(claim.job)
            .fetch_optional(&mut *conn)
            .await?;
    match job {
        Some((v, h, state, attempt))
            if v == version.get()
                && h == host.get()
                && state == "running"
                && attempt == i64::from(claim.attempt) => {}
        _ => return Ok(Some("the job no longer holds this attempt".into())),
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
    if !namespace::effective_targets(conn, node.get())
        .await?
        .contains(&host)
    {
        return Ok(Some("the host is no longer a target of the file".into()));
    }
    Ok(None)
}

async fn host_is_complete(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    identity: &VersionIdentity,
) -> Result<bool, PoolError> {
    let stored: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM shard_objects \
         WHERE version_id = ? AND host_id = ? AND state = 'stored'",
    )
    .bind(version.get())
    .bind(host.get())
    .fetch_one(&mut *conn)
    .await?;
    let expected = identity.stripe_count() * u64::from(identity.profile().total_shards());
    Ok(u64::try_from(stored).ok() == Some(expected))
}

async fn set_attempt_state(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    upload: &Upload,
    attempt: u32,
    state: ShardState,
    mac: Option<&[u8; TRAILER_LEN]>,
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

/// Once the host is complete (in the transaction that completes it): its new
/// shards become observed usage, and its reservations for the version end.
async fn settle_mirror(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    attempt: u32,
) -> Result<(), PoolError> {
    sqlx::query(
        "UPDATE account_capacity SET bytes_used = bytes_used + s.bytes, \
         objects_used = objects_used + s.objects \
         FROM (SELECT account_id, SUM(object_len) AS bytes, COUNT(*) AS objects \
               FROM shard_objects WHERE version_id = ? AND host_id = ? AND attempt = ? \
               AND state = 'stored' GROUP BY account_id) AS s \
         WHERE account_capacity.account_id = s.account_id",
    )
    .bind(version.get())
    .bind(host.get())
    .bind(i64::from(attempt))
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM capacity_reservations WHERE version_id = ? \
         AND account_id IN (SELECT id FROM accounts WHERE host_id = ?)",
    )
    .bind(version.get())
    .bind(host.get())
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

fn describe(blocked: &Blocked) -> String {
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
