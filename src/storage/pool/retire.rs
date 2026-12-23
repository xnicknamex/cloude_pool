//! Removing a host's copy of a version (M5-3, ADR 0013 section 4).
//!
//! The owner has excluded the host; a running `remove` job lets
//! [`Pool::retire`] delete the copy. Before each stripe's objects are
//! deleted:
//!
//! 1. every shard of the stripe is looked up (`head`) on the surviving
//!    hosts, so a survivor that is unreachable or lost objects stops the
//!    removal;
//! 2. one transaction checks the claim and the policy again, checks that at
//!    least `min_complete_mirrors` of those hosts are still complete
//!    survivors ([`Pool::survivors`]), and marks the stripe's shards
//!    `retiring`. From then on they count for nothing, so no other removal
//!    can rely on them, whatever becomes of the deletes.
//!
//! Survivors must be targets of the file. A host whose removal the owner
//! confirmed is excluded in the same transaction, so of two competing
//! removals the second sees the first.
//!
//! Reads that chose their sources before the survivors were known to be
//! complete are waited for first (`pins`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use sqlx::SqliteConnection;

use super::mirror::{Wants, check_claim, mark_retiring};
use super::rows::{self, LiveShard};
use super::{MirrorClaim, MirrorOutcome, Pool, PoolError};
use crate::hosts::{AccountId, HostId};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, id_list, in_transaction};
use crate::namespace::{self, FileVersionId};

/// How long one run waits for older reads of the version to end.
const PIN_WAIT: Duration = Duration::from_secs(60);

impl Pool {
    /// Deletes `host`'s copy of `version` under `claim`, as long as enough
    /// other complete copies survive. What cannot be deleted now stays
    /// recorded, and the run is [`MirrorOutcome::Blocked`].
    pub async fn retire(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
    ) -> Result<MirrorOutcome, PoolError> {
        let mut present: BTreeSet<HostId> = match self.gate(version, host, claim, None, &[]).await?
        {
            Ok(survivors) => survivors,
            Err(stop) => return Ok(stop),
        };
        let mut stripes: BTreeMap<u64, Vec<LiveShard>> = BTreeMap::new();
        for row in self.live_on_host(version, host).await? {
            stripes.entry(row.shard.stripe).or_default().push(row);
        }
        if stripes.is_empty() {
            return Ok(MirrorOutcome::Complete);
        }
        if !self.pins.drained(version, PIN_WAIT).await {
            return Ok(MirrorOutcome::Blocked(
                "excluded; cleanup pending: the file is being read from this copy".into(),
            ));
        }
        // The whole survivors first, so that nothing is deleted when a
        // later stripe would stop the removal anyway.
        let Some(count) = self.stripe_count(version).await? else {
            return Ok(MirrorOutcome::Complete);
        };
        for stripe in 0..count {
            present = self.present_on(version, stripe, present).await?;
        }
        let mut pending: Option<(u64, String)> = None;
        for (at, (stripe, shards)) in stripes.into_iter().enumerate() {
            if at > 0 {
                present = self.present_on(version, stripe, present).await?;
            }
            if let Err(stop) = self
                .gate(version, host, claim, Some(&present), &shards)
                .await?
            {
                return Ok(stop);
            }
            for (_, error) in self.delete_shards(version, host, shards).await? {
                pending.get_or_insert((0, error.to_string())).0 += 1;
            }
        }
        Ok(match pending {
            None => MirrorOutcome::Complete,
            Some((n, error)) => MirrorOutcome::Blocked(format!(
                "excluded; cleanup pending: {n} objects could not be deleted: {error}"
            )),
        })
    }

    /// Checks, in one transaction, that the removal may go on, and marks
    /// `shards` as being retired. Returns the survivors, restricted to
    /// `present` when given.
    async fn gate(
        &self,
        version: FileVersionId,
        host: HostId,
        claim: MirrorClaim,
        present: Option<&BTreeSet<HostId>>,
        shards: &[LiveShard],
    ) -> Result<Result<BTreeSet<HostId>, MirrorOutcome>, PoolError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                if let Some(reason) =
                    check_claim(conn, version, host, claim, Wants::NoTarget).await?
                {
                    return Ok(Err(MirrorOutcome::Stale(reason)));
                }
                let mut survivors = self.survivors(conn, version, host).await?;
                if let Some(present) = present {
                    survivors.retain(|h| present.contains(h));
                }
                let floor = min_complete_mirrors(conn).await?;
                if survivors.len() < floor {
                    return Ok(Err(MirrorOutcome::Blocked(format!(
                        "excluded; cleanup pending: {} other complete mirrors are available, \
                         {floor} must survive",
                        survivors.len()
                    ))));
                }
                for row in shards {
                    mark_retiring(conn, version, host, row).await?;
                }
                Ok(Ok(survivors))
            },
        )
        .await
    }

    /// The hosts that would keep a complete copy of `version` without
    /// `host`: targets of its file that hold every shard on record, none of
    /// it damaged, being retired, or under an unfinished repair, all of it on active
    /// accounts opened in this run.
    pub(crate) async fn survivors(
        &self,
        conn: &mut SqliteConnection,
        version: FileVersionId,
        host: HostId,
    ) -> Result<BTreeSet<HostId>, PoolError> {
        let mut targets = namespace::Targets::default();
        let mut survivors = self
            .survivors_of(conn, &[version], host, &mut targets)
            .await?;
        Ok(survivors.remove(&version).unwrap_or_default())
    }

    /// [`Self::survivors`] of many versions. One without any may be left out.
    pub(crate) async fn survivors_of(
        &self,
        conn: &mut SqliteConnection,
        versions: &[FileVersionId],
        host: HostId,
        targets: &mut namespace::Targets,
    ) -> Result<HashMap<FileVersionId, BTreeSet<HostId>>, PoolError> {
        let active: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM accounts WHERE lifecycle = 'active'")
                .fetch_all(&mut *conn)
                .await?;
        let usable = active
            .into_iter()
            .filter(|&id| self.backends.readable(AccountId::new(id)));
        let complete: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT s.version_id, s.host_id, v.node_id FROM json_each(?1) j \
             CROSS JOIN file_versions v ON v.id = j.value \
             CROSS JOIN version_content c ON c.version_id = v.id \
             CROSS JOIN shard_objects s ON s.version_id = v.id \
             WHERE v.node_id IS NOT NULL AND s.host_id <> ?3 \
               AND s.state = 'stored' AND s.retiring = 0 AND s.damage IS NULL \
               AND s.account_id IN (SELECT value FROM json_each(?2)) \
             GROUP BY s.version_id, s.host_id \
             HAVING COUNT(*) = c.stripe_count * (c.data_shards + c.parity_shards) \
               AND NOT EXISTS (SELECT 1 FROM mirror_jobs j \
                   WHERE j.version_id = s.version_id AND j.host_id = s.host_id \
                     AND j.kind = 'repair' AND j.state IN ('queued', 'running', 'blocked'))",
        )
        .bind(id_list(versions.iter().map(|v| v.get())))
        .bind(id_list(usable))
        .bind(host.get())
        .fetch_all(&mut *conn)
        .await?;
        let targets = targets.of(conn, complete.iter().map(|c| c.2)).await?;
        let mut out: HashMap<FileVersionId, BTreeSet<HostId>> = HashMap::new();
        for (version, host, node) in complete {
            let host = HostId::new(host);
            if targets.get(&node).is_some_and(|t| t.contains(&host)) {
                out.entry(FileVersionId::new(version))
                    .or_default()
                    .insert(host);
            }
        }
        Ok(out)
    }

    async fn stripe_count(&self, version: FileVersionId) -> Result<Option<u64>, PoolError> {
        let pool_id = self.pool_id;
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let v = namespace::file_version_in(conn, version).await?;
                let identity = rows::identity(conn, pool_id, version, v.size_bytes).await?;
                Ok(identity.map(|identity| identity.stripe_count()))
            },
        )
        .await
    }

    /// The hosts among `hosts` whose recorded shards of `stripe` all exist
    /// with their recorded length now.
    // This is existence and length, not content: each object's MAC was
    // checked against the encoder's when it was stored, and is checked again
    // by the background verification.
    async fn present_on(
        &self,
        version: FileVersionId,
        stripe: u64,
        mut hosts: BTreeSet<HostId>,
    ) -> Result<BTreeSet<HostId>, PoolError> {
        let shards = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                rows::stored_shards(conn, version, stripe..=stripe).await
            },
        )
        .await?;
        let lost: Vec<Option<HostId>> =
            stream::iter(shards.into_iter().filter(|s| hosts.contains(&s.host)))
                .map(|shard| async move {
                    let found = match self.backends.get(shard.account) {
                        Some(backend) => backend.head(&shard.name).await.ok(),
                        None => None,
                    };
                    (found.map(|f| f.len) != Some(shard.len)).then_some(shard.host)
                })
                .buffer_unordered(self.options.parallel_transfers)
                .collect()
                .await;
        for host in lost.into_iter().flatten() {
            hosts.remove(&host);
        }
        Ok(hosts)
    }
}

/// Complete mirrors that must survive a removal (owner decision: 2).
pub(crate) async fn min_complete_mirrors(conn: &mut SqliteConnection) -> Result<usize, PoolError> {
    let floor: i64 = sqlx::query_scalar("SELECT min_complete_mirrors FROM mirror_settings")
        .fetch_one(&mut *conn)
        .await?;
    usize::try_from(floor).map_err(|_| PoolError::Corrupt(format!("mirror floor {floor}")))
}
