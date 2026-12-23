//! Moving shards off accounts that leave (M6-5, ADR 0014 section 6): a
//! draining account, or one the owner declared lost.
//!
//! Each shard is stored again on another account of its host that holds no
//! other index of the stripe, read back, and verified. One transaction then
//! lets the new row count and takes the old one out. Until that commit the
//! old shard counts and nothing about it changes; its object is deleted
//! after the reads that may still use it. A lost account is never asked:
//! what is recorded there waits until the account returns.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use sqlx::SqliteConnection;

use super::mirror::{
    Produced, Wants, check_claim, describe, insert_attempt, mark_retiring, record_uploads,
    remove_produced,
};
use super::rows::{self, LiveShard, ShardRow, to_u64};
use super::write::{Outcome, Upload};
use super::{MirrorClaim, MirrorOutcome, Pool, PoolError, now_ms, remove_staging};
use crate::hosts::{AccountId, HostId};
use crate::metadata::{BEGIN_WRITE, id_list, in_transaction};
use crate::namespace::{self, FileVersionId};
use crate::storage::format::{VersionIdentity, VersionKeys};
use crate::storage::placement::{StripeNeed, host_candidates, plan_missing, reserve_mirror_in};

/// How long one run waits for older reads of the version to end.
const PIN_WAIT: Duration = Duration::from_secs(60);
/// Shards of one version moved at once; rebuilding one stages a stripe.
const PARALLEL: usize = 2;
/// Versions looked up by one statement.
const BATCH: usize = 500;
/// Versions a preview names.
pub const LEAVING_NAMED: usize = 10;

/// A stored shard and the account that takes it over.
struct Move {
    from: LiveShard,
    to: AccountId,
}

enum Plan {
    Stop(MirrorOutcome),
    Move(VersionIdentity, Vec<Move>),
}

/// What draining an account would move, and what stands against it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrainRoom {
    pub versions: u64,
    pub objects: u64,
    pub object_bytes: u64,
    /// Objects a drain does not move: of deleted files, of hosts their file
    /// no longer targets, and those already being deleted.
    pub others: u64,
    /// Versions whose shards have no other account to go to, some of them,
    /// and why.
    pub blocked_versions: u64,
    pub first_blocked: Vec<FileVersionId>,
    pub reason: Option<String>,
}

/// What declaring an account lost would give up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LossImpact {
    pub versions: u64,
    pub objects: u64,
    pub object_bytes: u64,
    /// Versions of live files that could not be read any more without the
    /// account, by id, even once every other account is back.
    pub unreadable: Vec<FileVersionId>,
}

impl Pool {
    /// Moves the shards of `version` on `host`'s leaving accounts to other
    /// accounts under `claim`. What cannot be moved now stays where it is,
    /// and the run is [`MirrorOutcome::Blocked`].
    pub async fn relocate(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
    ) -> Result<MirrorOutcome, PoolError> {
        if let Some(stop) = self.delete_uncounted(version, host).await? {
            return Ok(stop);
        }
        let (identity, moves) = match self.plan_moves(version, host, claim).await? {
            Plan::Stop(outcome) => return Ok(outcome),
            Plan::Move(identity, moves) => (identity, moves),
        };
        let moved = self
            .move_shards(version, host, claim, &identity, &moves)
            .await;
        if !matches!(moved, Ok(None)) {
            // Best effort: what stays is deleted before the next run. A
            // stored shard has replaced its old one and must stay.
            if let Ok(live) = self.live_on_host(version, host).await {
                let own = live
                    .into_iter()
                    .filter(|row| row.attempt == i64::from(claim.attempt) && !row.stored)
                    .collect();
                let _ = self.delete_shards(version, host, own).await;
            }
        }
        if let Some(stop) = moved? {
            return Ok(stop);
        }
        Ok(self
            .delete_uncounted(version, host)
            .await?
            .unwrap_or(MirrorOutcome::Complete))
    }

    /// Deletes the version's objects on `host` that count for nothing, once
    /// no older read may use them. Returns why some are left, if so.
    async fn delete_uncounted(
        &self,
        version: FileVersionId,
        host: HostId,
    ) -> Result<Option<MirrorOutcome>, PoolError> {
        let uncounted: Vec<LiveShard> = self
            .live_on_host(version, host)
            .await?
            .into_iter()
            .filter(|row| !row.counts())
            .collect();
        if uncounted.is_empty() {
            return Ok(None);
        }
        if !self.pins.drained(version, PIN_WAIT).await {
            return Ok(Some(MirrorOutcome::Blocked(
                "cleanup pending: the file is being read from the old account".into(),
            )));
        }
        let failed = self.delete_shards(version, host, uncounted).await?;
        Ok(failed.first().map(|(_, error)| {
            MirrorOutcome::Blocked(format!(
                "cleanup pending: {} objects could not be deleted: {error}",
                failed.len()
            ))
        }))
    }

    async fn plan_moves(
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
                    return Ok(Plan::Stop(MirrorOutcome::Complete));
                };
                let leaving = leaving_on(conn, host).await?;
                let lost = rows::lost_accounts(conn).await?;
                let mut stripes: BTreeMap<u64, Vec<LiveShard>> = BTreeMap::new();
                for row in rows::live_on_host(conn, version, host).await? {
                    if row.counts() {
                        stripes.entry(row.shard.stripe).or_default().push(row);
                    } else if !lost.contains(&row.shard.account) {
                        return Ok(Plan::Stop(MirrorOutcome::Blocked(
                            "the host holds shards of unknown state".into(),
                        )));
                    }
                }
                let mut needs = Vec::new();
                let mut from = Vec::new();
                for (stripe, held) in stripes {
                    let taken: Vec<AccountId> = held.iter().map(|r| r.shard.account).collect();
                    let going: Vec<LiveShard> = held
                        .into_iter()
                        .filter(|row| leaving.contains(&row.shard.account))
                        .collect();
                    if going.is_empty() {
                        continue;
                    }
                    needs.push(StripeNeed {
                        stripe,
                        object_len: identity.object_len(stripe)?,
                        count: going.len(),
                        taken,
                    });
                    from.push(going);
                }
                if needs.is_empty() {
                    return Ok(Plan::Stop(MirrorOutcome::Complete));
                }
                let unavailable = self.unavailable_on(conn, host).await?;
                let placed = reserve_mirror_in(
                    conn,
                    version,
                    &identity,
                    host,
                    Some(needs),
                    &unavailable,
                    policy,
                    now,
                )
                .await?;
                let placement = match placed {
                    Ok(placement) => placement,
                    Err(blocked) => {
                        return Ok(Plan::Stop(MirrorOutcome::Blocked(describe(&blocked))));
                    }
                };
                let mut moves = Vec::new();
                for (going, accounts) in from.into_iter().zip(placement.stripes) {
                    for (from, to) in going.into_iter().zip(accounts) {
                        let (stripe, index) = (from.shard.stripe, from.shard.index);
                        insert_attempt(conn, &identity, host, stripe, index, to, claim.attempt)
                            .await?;
                        moves.push(Move { from, to });
                    }
                }
                Ok(Plan::Move(identity, moves))
            },
        )
        .await
    }

    /// Returns what stopped the moves, if anything did.
    async fn move_shards(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
        identity: &VersionIdentity,
        moves: &[Move],
    ) -> Result<Option<MirrorOutcome>, PoolError> {
        let keys = self.keys_of(identity)?;
        for group in moves.chunks(PARALLEL) {
            // All of a group end before the run does: no upload is left
            // running when its rows are cleaned up.
            let ended = join_all(
                group
                    .iter()
                    .map(|one| self.move_shard(version, host, claim, &keys, one)),
            )
            .await;
            for stop in ended {
                if let Some(stop) = stop? {
                    return Ok(Some(stop));
                }
            }
        }
        Ok(None)
    }

    async fn move_shard(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
        keys: &Arc<VersionKeys>,
        one: &Move,
    ) -> Result<Option<MirrorOutcome>, PoolError> {
        let shard = &one.from.shard;
        let produced = match self.obtain(version, host, keys, &one.from).await? {
            Ok(produced) => produced,
            Err(reason) => return Ok(Some(MirrorOutcome::Blocked(reason))),
        };
        let upload = Upload {
            host,
            stripe: shard.stripe,
            index: shard.index,
            account: one.to,
            name: shard.name.clone(),
            path: produced.path.clone(),
            len: shard.len,
            mac: produced.mac,
        };
        let outcome = self.put_shard(keys, &upload).await;
        remove_produced(std::slice::from_ref(&produced)).await;
        let outcome = match outcome? {
            Outcome::Stored => self.read_back(keys, &upload).await?,
            other => other,
        };
        let results = [(upload, outcome)];
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                if let Some(reason) = check_claim(conn, version, host, claim, Wants::Target).await?
                {
                    return Ok(Some(MirrorOutcome::Stale(reason)));
                }
                if !leaving_on(conn, host).await?.contains(&shard.account) {
                    return Ok(Some(MirrorOutcome::Stale(
                        "the account is no longer being emptied".into(),
                    )));
                }
                if matches!(results[0].1, Outcome::Stored) {
                    mark_retiring(conn, version, host, &one.from).await?;
                }
                record_uploads(conn, version, claim.attempt, &results).await
            },
        )
        .await
    }

    /// The verified shard object: from its own account while that can be
    /// read, else from another host or rebuilt. The inner error says why it
    /// cannot be had now.
    async fn obtain(
        &self,
        version: FileVersionId,
        host: HostId,
        keys: &Arc<VersionKeys>,
        from: &LiveShard,
    ) -> Result<Result<Produced, String>, PoolError> {
        let shard = &from.shard;
        let path = self.staging_path(&format!("{}-m", version.get()));
        match self.fetch_verified(keys, shard, path.clone()).await {
            Ok(Ok(mac)) if from.mac.as_deref() == Some(mac.as_slice()) => {
                return Ok(Ok(Produced {
                    index: shard.index,
                    path,
                    mac,
                }));
            }
            Ok(_) => remove_staging(&[path]).await,
            Err(e) => {
                remove_staging(&[path]).await;
                return Err(e);
            }
        }
        let built = self
            .produce(version, host, keys, shard.stripe, &[shard.index])
            .await?;
        Ok(built.and_then(|mut shards| {
            shards
                .pop()
                .ok_or_else(|| "the shard could not be rebuilt".into())
        }))
    }

    /// Downloads and verifies what was just stored: the old copy goes only
    /// for one that can be read.
    async fn read_back(
        &self,
        keys: &Arc<VersionKeys>,
        upload: &Upload,
    ) -> Result<Outcome, PoolError> {
        let shard = ShardRow {
            host: upload.host,
            stripe: upload.stripe,
            index: upload.index,
            account: upload.account,
            name: upload.name.clone(),
            len: upload.len,
        };
        let path = self.staging_path("c");
        let found = self.fetch_verified(keys, &shard, path.clone()).await;
        remove_staging(&[path]).await;
        Ok(match found? {
            Ok(mac) if mac == upload.mac => Outcome::Stored,
            Ok(_) => Outcome::Unknown(None),
            Err(e) => Outcome::Unknown(Some(e)),
        })
    }

    /// What a drain of `account` would move now, and whether every shard
    /// has a place: first each version on its own, then all together.
    // shortcut: plans every shard of the account in memory, inside the
    // caller's transaction (0.3 s for 25,000). Plan in batches if accounts
    // hold millions.
    pub(crate) async fn drain_room(
        &self,
        conn: &mut SqliteConnection,
        account: AccountId,
    ) -> Result<DrainRoom, PoolError> {
        let host = account_host(conn, account).await?;
        let held = held_shards(conn, account).await?;
        let mut room = DrainRoom::default();
        let mut versions: BTreeMap<i64, (u8, Vec<StripeNeed>)> = BTreeMap::new();
        for shard in held {
            if !shard.wanted {
                room.others += 1;
                continue;
            }
            room.objects += 1;
            room.object_bytes += shard.len;
            versions
                .entry(shard.version)
                .or_insert_with(|| (shard.total, Vec::new()))
                .1
                .push(StripeNeed {
                    stripe: shard.stripe,
                    object_len: shard.len,
                    count: 1,
                    taken: shard.taken,
                });
        }
        room.versions = versions.len() as u64;
        // Each need names the account itself as taken.
        let unavailable = self.unavailable_on(conn, host).await?;
        let candidates = host_candidates(conn, host, &unavailable).await?;
        let mut widest = 0;
        let mut all = Vec::new();
        for (version, (total, needs)) in versions {
            if let Err(blocked) = plan_missing(&candidates, total, needs.clone()) {
                room.blocked_versions += 1;
                if room.first_blocked.len() < LEAVING_NAMED {
                    room.first_blocked.push(FileVersionId::new(version));
                }
                room.reason.get_or_insert_with(|| describe(&blocked));
            }
            widest = widest.max(total);
            all.extend(needs);
        }
        if room.reason.is_none()
            && !all.is_empty()
            && plan_missing(&candidates, widest, all).is_err()
        {
            room.reason = Some("the other accounts of the host lack room for all of it".into());
        }
        Ok(room)
    }

    /// What is lost if `account` never comes back.
    pub(crate) async fn loss_impact(
        &self,
        conn: &mut SqliteConnection,
        account: AccountId,
    ) -> Result<LossImpact, PoolError> {
        let mut impact = LossImpact::default();
        let mut versions = BTreeSet::new();
        for shard in held_shards(conn, account).await? {
            if shard.live && shard.counted {
                impact.objects += 1;
                impact.object_bytes += shard.len;
                versions.insert(shard.version);
            }
        }
        impact.versions = versions.len() as u64;
        let mut gone = rows::lost_accounts(conn).await?;
        gone.insert(account);
        let gone = id_list(gone.into_iter().map(AccountId::get));
        let versions: Vec<i64> = versions.into_iter().collect();
        for batch in versions.chunks(BATCH) {
            // Every stripe needs k distinct indexes elsewhere.
            let unreadable: Vec<i64> = sqlx::query_scalar(
                "SELECT c.version_id FROM json_each(?1) j \
                 CROSS JOIN version_content c ON c.version_id = j.value \
                 WHERE c.stripe_count > (SELECT COUNT(*) FROM ( \
                     SELECT 1 FROM shard_objects s WHERE s.version_id = c.version_id \
                       AND s.state = 'stored' AND s.retiring = 0 AND s.damage IS NULL \
                       AND s.account_id NOT IN (SELECT value FROM json_each(?2)) \
                     GROUP BY s.stripe HAVING COUNT(DISTINCT s.shard_index) >= c.data_shards)) \
                 ORDER BY c.version_id",
            )
            .bind(id_list(batch.iter().copied()))
            .bind(&gone)
            .fetch_all(&mut *conn)
            .await?;
            impact
                .unreadable
                .extend(unreadable.into_iter().map(FileVersionId::new));
        }
        Ok(impact)
    }
}

/// The accounts of `host` whose shards are to move now.
async fn leaving_on(
    conn: &mut SqliteConnection,
    host: HostId,
) -> Result<HashSet<AccountId>, PoolError> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT l.account_id FROM account_leaving l JOIN accounts a ON a.id = l.account_id \
         WHERE a.host_id = ? AND l.paused = 0",
    )
    .bind(host.get())
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids.into_iter().map(AccountId::new).collect())
}

async fn account_host(
    conn: &mut SqliteConnection,
    account: AccountId,
) -> Result<HostId, PoolError> {
    let host: i64 = sqlx::query_scalar("SELECT host_id FROM accounts WHERE id = ?")
        .bind(account.get())
        .fetch_one(&mut *conn)
        .await?;
    Ok(HostId::new(host))
}

/// An object that may exist on an account.
struct Held {
    version: i64,
    stripe: u64,
    len: u64,
    total: u8,
    taken: Vec<AccountId>,
    /// Its row counts as part of a copy.
    counted: bool,
    /// Of a committed version of a file that is not deleted.
    live: bool,
    /// Counted, live, and its file targets the account's host.
    wanted: bool,
}

async fn held_shards(
    conn: &mut SqliteConnection,
    account: AccountId,
) -> Result<Vec<Held>, PoolError> {
    #[derive(sqlx::FromRow)]
    struct Raw {
        version_id: i64,
        node_id: Option<i64>,
        stripe: i64,
        object_len: i64,
        total: i64,
        taken: String,
        counted: bool,
        live: bool,
    }
    let host = account_host(conn, account).await?;
    let found: Vec<Raw> = sqlx::query_as(
        "SELECT s.version_id, v.node_id, s.stripe, s.object_len, \
           c.data_shards + c.parity_shards AS total, \
           (SELECT group_concat(t.account_id) FROM shard_objects t \
            WHERE t.version_id = s.version_id AND t.host_id = s.host_id \
              AND t.stripe = s.stripe AND t.state <> 'absent') AS taken, \
           s.state = 'stored' AND s.retiring = 0 AS counted, \
           v.state = 'committed' AND n.id IS NOT NULL AND n.deleted_at_ms IS NULL AS live \
         FROM shard_objects s JOIN file_versions v ON v.id = s.version_id \
         JOIN version_content c ON c.version_id = s.version_id \
         LEFT JOIN nodes n ON n.id = v.node_id \
         WHERE s.account_id = ? AND s.state <> 'absent' \
         ORDER BY s.version_id, s.stripe",
    )
    .bind(account.get())
    .fetch_all(&mut *conn)
    .await?;
    let nodes: BTreeSet<i64> = found
        .iter()
        .filter(|row| row.counted && row.live)
        .filter_map(|row| row.node_id)
        .collect();
    let targets = namespace::Targets::default().of(conn, nodes).await?;
    let mut held = Vec::with_capacity(found.len());
    for row in found {
        let wanted = row.counted
            && row.live
            && row
                .node_id
                .and_then(|node| targets.get(&node))
                .is_some_and(|t| t.contains(&host));
        held.push(Held {
            version: row.version_id,
            stripe: to_u64(row.stripe, "stripe")?,
            len: to_u64(row.object_len, "object length")?,
            total: u8::try_from(row.total)
                .map_err(|_| PoolError::Corrupt(format!("shard count {}", row.total)))?,
            taken: row
                .taken
                .split(',')
                .filter_map(|id| id.parse().ok().map(AccountId::new))
                .collect(),
            counted: row.counted,
            live: row.live,
            wanted,
        });
    }
    Ok(held)
}
