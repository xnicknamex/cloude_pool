//! SQL for version content and shard rows. Every function runs inside a
//! transaction the caller owns.

use std::collections::HashSet;
use std::ops::RangeInclusive;

use sqlx::SqliteConnection;

use futures_util::TryStreamExt;

use super::{AccountShards, HostCopy, PoolError, ShardState};
use crate::hosts::{AccountId, HostId, ObjectName};
use crate::namespace::FileVersionId;
use crate::storage::format::{
    KeyId, PoolId, Profile, ShardIndex, TRAILER_LEN, VersionIdentity, VersionSalt,
};

pub(super) fn to_i64(value: u64) -> Result<i64, PoolError> {
    i64::try_from(value).map_err(|_| PoolError::Corrupt(format!("{value} exceeds SQLite range")))
}

pub(super) fn to_u64(value: i64, what: &str) -> Result<u64, PoolError> {
    u64::try_from(value).map_err(|_| PoolError::Corrupt(format!("negative {what} {value}")))
}

/// The deterministic, unique name of one shard object. The pool id and a
/// salt prefix keep names unique even if a restored database reuses a
/// version id; the same name always means the same identity and bytes.
pub(super) fn object_name(
    identity: &VersionIdentity,
    stripe: u64,
    index: ShardIndex,
) -> Result<ObjectName, PoolError> {
    let name = format!(
        "cp-{}-v{}-{}-s{}-i{}",
        identity.pool_id().to_hex(),
        identity.version_id(),
        crate::storage::format::hex(&identity.salt().as_bytes()[..4]),
        stripe,
        index.get()
    );
    ObjectName::new(name).map_err(|e| PoolError::Corrupt(format!("object name: {e}")))
}

pub(super) async fn pool_id(conn: &mut SqliteConnection) -> Result<PoolId, PoolError> {
    let raw: Vec<u8> = sqlx::query_scalar("SELECT pool_id FROM pool_identity WHERE singleton = 1")
        .fetch_one(&mut *conn)
        .await?;
    let bytes: [u8; 16] = raw
        .try_into()
        .map_err(|_| PoolError::Corrupt("pool id is not 16 bytes".into()))?;
    Ok(PoolId::from_bytes(bytes))
}

pub(super) async fn insert_content(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    identity: &VersionIdentity,
) -> Result<(), PoolError> {
    let profile = identity.profile();
    sqlx::query(
        "INSERT INTO version_content (version_id, key_id, salt, data_shards, parity_shards, \
         frames_per_stripe, stripe_count) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(version.get())
    .bind(i64::from(identity.key_id().get()))
    .bind(identity.salt().as_bytes().as_slice())
    .bind(i64::from(profile.data_shards()))
    .bind(i64::from(profile.parity_shards()))
    .bind(i64::from(identity.frames_per_stripe()))
    .bind(to_i64(identity.stripe_count())?)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct ContentRow {
    key_id: i64,
    salt: Vec<u8>,
    data_shards: i64,
    parity_shards: i64,
    frames_per_stripe: i64,
    stripe_count: i64,
}

/// The identity of a version with content, or `None` for a version without.
pub(super) async fn identity(
    conn: &mut SqliteConnection,
    pool: PoolId,
    version: FileVersionId,
    plaintext_len: u64,
) -> Result<Option<VersionIdentity>, PoolError> {
    let row: Option<ContentRow> = sqlx::query_as(
        "SELECT key_id, salt, data_shards, parity_shards, frames_per_stripe, stripe_count \
         FROM version_content WHERE version_id = ?",
    )
    .bind(version.get())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let corrupt = |what: &str| PoolError::Corrupt(format!("version {}: {what}", version.get()));
    let key_id = u32::try_from(row.key_id).map_err(|_| corrupt("key id"))?;
    let salt: [u8; 32] = row.salt.try_into().map_err(|_| corrupt("salt length"))?;
    let profile = u8::try_from(row.data_shards)
        .ok()
        .zip(u8::try_from(row.parity_shards).ok())
        .and_then(|(k, m)| Profile::from_counts(k, m))
        .ok_or_else(|| corrupt("profile"))?;
    let fps = u32::try_from(row.frames_per_stripe).map_err(|_| corrupt("frames per stripe"))?;
    let identity = VersionIdentity::new(
        pool,
        KeyId::new(key_id),
        to_u64(version.get(), "version id")?,
        VersionSalt::from_bytes(salt),
        plaintext_len,
        profile,
        fps,
    )?;
    if to_i64(identity.stripe_count())? != row.stripe_count {
        return Err(corrupt("stripe count"));
    }
    Ok(Some(identity))
}

pub(super) async fn insert_planned(
    conn: &mut SqliteConnection,
    identity: &VersionIdentity,
    host: HostId,
    stripe: u64,
    index: ShardIndex,
    account: AccountId,
) -> Result<(), PoolError> {
    sqlx::query(
        "INSERT INTO shard_objects (version_id, host_id, stripe, shard_index, account_id, \
         object_name, object_len, state) VALUES (?, ?, ?, ?, ?, ?, ?, 'planned')",
    )
    .bind(to_i64(identity.version_id())?)
    .bind(host.get())
    .bind(to_i64(stripe)?)
    .bind(i64::from(index.get()))
    .bind(account.get())
    .bind(object_name(identity, stripe, index)?.as_str())
    .bind(to_i64(identity.object_len(stripe)?)?)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Moves the slot's one row that may exist (not `absent`; ADR 0013).
pub(super) async fn set_state(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    stripe: u64,
    index: ShardIndex,
    state: ShardState,
    mac: Option<&[u8; TRAILER_LEN]>,
) -> Result<(), PoolError> {
    let changed = sqlx::query(
        "UPDATE shard_objects SET state = ?, mac = COALESCE(?, mac) \
         WHERE version_id = ? AND host_id = ? AND stripe = ? AND shard_index = ? \
         AND state <> 'absent'",
    )
    .bind(state.as_sql())
    .bind(mac.map(|m| m.as_slice()))
    .bind(version.get())
    .bind(host.get())
    .bind(to_i64(stripe)?)
    .bind(i64::from(index.get()))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if changed == 1 {
        Ok(())
    } else {
        Err(PoolError::Corrupt(format!(
            "shard row v{} h{} s{stripe} i{} missing",
            version.get(),
            host.get(),
            index.get()
        )))
    }
}

/// One shard row as reads and cleanup need it.
#[derive(Clone, Debug)]
pub(super) struct ShardRow {
    pub host: HostId,
    pub stripe: u64,
    pub index: ShardIndex,
    pub account: AccountId,
    pub name: ObjectName,
    pub len: u64,
}

#[derive(sqlx::FromRow)]
struct RawShardRow {
    host_id: i64,
    stripe: i64,
    shard_index: i64,
    account_id: i64,
    object_name: String,
    object_len: i64,
}

impl RawShardRow {
    fn into_row(self) -> Result<ShardRow, PoolError> {
        let index = u8::try_from(self.shard_index)
            .map_err(|_| PoolError::Corrupt(format!("shard index {}", self.shard_index)))?;
        Ok(ShardRow {
            host: HostId::new(self.host_id),
            stripe: to_u64(self.stripe, "stripe")?,
            index: ShardIndex::new(index),
            account: AccountId::new(self.account_id),
            name: ObjectName::new(self.object_name)
                .map_err(|e| PoolError::Corrupt(format!("stored object name: {e}")))?,
            len: to_u64(self.object_len, "object length")?,
        })
    }
}

/// Stored shards of a version in `stripes`, ordered by stripe, index, then
/// host. Shards being retired may already be gone, and damaged ones fail: they
/// come last.
// shortcut: SQLite still walks the version's primary-key entries, since
// `host_id` precedes `stripe` in the key; only matching rows are decoded.
// Add an index on (version_id, stripe) if large files read slowly.
pub(super) async fn stored_shards(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    stripes: RangeInclusive<u64>,
) -> Result<Vec<ShardRow>, PoolError> {
    let (first, last) = stripes.into_inner();
    let rows: Vec<RawShardRow> = sqlx::query_as(
        "SELECT host_id, stripe, shard_index, account_id, object_name, object_len \
         FROM shard_objects WHERE version_id = ? AND state = 'stored' \
         AND stripe BETWEEN ? AND ? ORDER BY stripe, shard_index, \
         retiring OR damage IS NOT NULL, host_id",
    )
    .bind(version.get())
    .bind(i64::try_from(first).map_err(|_| PoolError::Corrupt(format!("stripe {first}")))?)
    .bind(i64::try_from(last).map_err(|_| PoolError::Corrupt(format!("stripe {last}")))?)
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter().map(RawShardRow::into_row).collect()
}

/// Shards that may exist on an account (planned or stored).
pub(super) async fn live_shards(
    conn: &mut SqliteConnection,
    version: FileVersionId,
) -> Result<Vec<ShardRow>, PoolError> {
    let rows: Vec<RawShardRow> = sqlx::query_as(
        "SELECT host_id, stripe, shard_index, account_id, object_name, object_len \
         FROM shard_objects WHERE version_id = ? AND state IN ('planned', 'stored') \
         ORDER BY host_id, stripe, shard_index",
    )
    .bind(version.get())
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter().map(RawShardRow::into_row).collect()
}

/// Per-host shard counts of a version with content.
pub(super) async fn host_copies(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    expected: u64,
) -> Result<Vec<HostCopy>, PoolError> {
    let rows: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT host_id, \
         SUM(state = 'stored' AND retiring = 0 AND damage IS NULL), \
         SUM(state = 'planned' OR (state = 'stored' AND (retiring = 1 OR damage IS NOT NULL))), \
         SUM(state = 'absent') \
         FROM shard_objects WHERE version_id = ? GROUP BY host_id ORDER BY host_id",
    )
    .bind(version.get())
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|(host, stored, planned, absent)| {
            Ok(HostCopy {
                host: HostId::new(host),
                expected,
                stored: to_u64(stored, "count")?,
                unknown: to_u64(planned, "count")?,
                absent: to_u64(absent, "count")?,
            })
        })
        .collect()
}

/// Per-account shard counts of a version, by host then account. The
/// `available` flag is left false for the caller to set.
pub(super) async fn account_shards(
    conn: &mut SqliteConnection,
    version: FileVersionId,
) -> Result<Vec<AccountShards>, PoolError> {
    #[derive(sqlx::FromRow)]
    struct Raw {
        host_id: i64,
        account_id: i64,
        stored: i64,
        unknown: i64,
        absent: i64,
        bytes: i64,
        indexes: i64,
        damaged: i64,
        unverified: i64,
        verified: Option<i64>,
    }
    let rows: Vec<Raw> = sqlx::query_as(
        "SELECT host_id, account_id, \
         SUM(held AND damage IS NULL) AS stored, \
         SUM(state = 'planned' OR (state = 'stored' AND retiring = 1)) AS unknown, \
         SUM(state = 'absent') AS absent, \
         COALESCE(SUM(CASE WHEN held AND damage IS NULL THEN object_len END), 0) AS bytes, \
         COALESCE(SUM(DISTINCT CASE WHEN held AND damage IS NULL \
                                    THEN 1 << shard_index END), 0) AS indexes, \
         SUM(held AND damage IS NOT NULL) AS damaged, \
         SUM(held AND verified_at_ms IS NULL) AS unverified, \
         MIN(CASE WHEN held THEN verified_at_ms END) AS verified \
         FROM (SELECT *, state = 'stored' AND retiring = 0 AS held FROM shard_objects \
               WHERE version_id = ?) \
         GROUP BY host_id, account_id ORDER BY host_id, account_id",
    )
    .bind(version.get())
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|r| {
            Ok(AccountShards {
                host: HostId::new(r.host_id),
                account: AccountId::new(r.account_id),
                stored: to_u64(r.stored, "count")?,
                unknown: to_u64(r.unknown, "count")?,
                absent: to_u64(r.absent, "count")?,
                stored_bytes: to_u64(r.bytes, "bytes")?,
                indexes: u8::try_from(r.indexes)
                    .map_err(|_| PoolError::Corrupt(format!("shard index mask {}", r.indexes)))?,
                damaged: to_u64(r.damaged, "count")?,
                unverified: to_u64(r.unverified, "count")?,
                verified_at_ms: r.verified,
                available: false,
            })
        })
        .collect()
}

/// The fewest distinct indexes any of the version's `stripes` stripes has
/// stored on accounts that are `available`; 0 if a stripe has none.
pub(super) async fn min_indexes(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    stripes: u64,
    available: impl Fn(AccountId) -> bool,
) -> Result<u8, PoolError> {
    let mut rows = sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT stripe, shard_index, account_id FROM shard_objects \
         WHERE version_id = ? AND state = 'stored' AND retiring = 0 AND damage IS NULL \
         ORDER BY stripe",
    )
    .bind(version.get())
    .fetch(&mut *conn);
    let mut min = u8::MAX;
    // The stripe being counted, and the indexes seen for it.
    let mut current: Option<(u64, u8)> = None;
    let mut expected_next = 0u64;
    while let Some((stripe, index, account)) = rows.try_next().await? {
        let stripe = to_u64(stripe, "stripe")?;
        if current.is_none_or(|(s, _)| s != stripe) {
            if let Some((_, mask)) = current {
                min = min.min(mask.count_ones() as u8);
            }
            // A stripe with no stored row at all has no index.
            if stripe != expected_next {
                min = 0;
            }
            expected_next = stripe + 1;
            current = Some((stripe, 0));
        }
        let bit = u32::try_from(index)
            .ok()
            .and_then(|i| 1u8.checked_shl(i))
            .ok_or_else(|| PoolError::Corrupt(format!("shard index {index}")))?;
        if available(AccountId::new(account))
            && let Some((_, mask)) = current.as_mut()
        {
            *mask |= bit;
        }
    }
    if let Some((_, mask)) = current {
        min = min.min(mask.count_ones() as u8);
    }
    if expected_next != stripes {
        min = 0;
    }
    Ok(min)
}

/// At commit (once, in the commit transaction): stored shards become
/// observed usage, and reservations shrink to the shards whose outcome is
/// still unknown.
pub(super) async fn settle_commit(
    conn: &mut SqliteConnection,
    version: FileVersionId,
) -> Result<(), PoolError> {
    sqlx::query(
        "UPDATE account_capacity SET bytes_used = bytes_used + s.bytes, \
         objects_used = objects_used + s.objects \
         FROM (SELECT account_id, SUM(object_len) AS bytes, COUNT(*) AS objects \
               FROM shard_objects WHERE version_id = ? AND state = 'stored' \
               GROUP BY account_id) AS s \
         WHERE account_capacity.account_id = s.account_id",
    )
    .bind(version.get())
    .execute(&mut *conn)
    .await?;
    shrink_reservations(conn, version, ShrinkTo::Planned).await
}

/// For an abandoned version (idempotent): reservations shrink to the shards
/// that may still exist.
pub(super) async fn settle_abandoned(
    conn: &mut SqliteConnection,
    version: FileVersionId,
) -> Result<(), PoolError> {
    shrink_reservations(conn, version, ShrinkTo::Live).await
}

/// Reservations of a committed version cover exactly its planned shards;
/// everything stored is observed usage (idempotent).
pub(super) async fn settle_planned(
    conn: &mut SqliteConnection,
    version: FileVersionId,
) -> Result<(), PoolError> {
    shrink_reservations(conn, version, ShrinkTo::Planned).await
}

/// Adds one stored object to its account's observed usage, or takes a
/// deleted one off again. A quota probe replaces the figure.
pub(super) async fn count_usage(
    conn: &mut SqliteConnection,
    account: AccountId,
    len: u64,
    stored: bool,
) -> Result<(), PoolError> {
    let sign = if stored { 1 } else { -1 };
    sqlx::query(
        "UPDATE account_capacity SET bytes_used = MAX(0, bytes_used + ?), \
         objects_used = MAX(0, objects_used + ?) WHERE account_id = ?",
    )
    .bind(sign * to_i64(len)?)
    .bind(sign)
    .bind(account.get())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// A shard row that may name an existing object (not `absent`).
#[derive(Clone, Debug)]
pub(super) struct LiveShard {
    pub shard: ShardRow,
    pub attempt: i64,
    pub stored: bool,
    /// Its delete may have been sent (migration 0012).
    pub retiring: bool,
    pub mac: Option<Vec<u8>>,
}

impl LiveShard {
    /// Whether it counts as part of the host's copy.
    pub(super) fn counts(&self) -> bool {
        self.stored && !self.retiring
    }
}

#[derive(sqlx::FromRow)]
struct RawLive {
    #[sqlx(flatten)]
    shard: RawShardRow,
    attempt: i64,
    stored: bool,
    retiring: bool,
    mac: Option<Vec<u8>>,
}

impl RawLive {
    fn into_live(self) -> Result<LiveShard, PoolError> {
        Ok(LiveShard {
            shard: self.shard.into_row()?,
            attempt: self.attempt,
            stored: self.stored,
            retiring: self.retiring,
            mac: self.mac,
        })
    }
}

/// The version's rows on `host` that may name an object, by stripe then
/// index.
pub(super) async fn live_on_host(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
) -> Result<Vec<LiveShard>, PoolError> {
    let rows: Vec<RawLive> = sqlx::query_as(
        "SELECT host_id, stripe, shard_index, account_id, object_name, object_len, attempt, \
         state = 'stored' AS stored, retiring, mac \
         FROM shard_objects WHERE version_id = ? AND host_id = ? AND state <> 'absent' \
         ORDER BY stripe, shard_index",
    )
    .bind(version.get())
    .bind(host.get())
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter().map(RawLive::into_live).collect()
}

/// The shard in row `row`, which exists: shard rows are never deleted.
pub(super) async fn live_row(
    conn: &mut SqliteConnection,
    row: i64,
) -> Result<LiveShard, PoolError> {
    let raw: RawLive = sqlx::query_as(
        "SELECT host_id, stripe, shard_index, account_id, object_name, object_len, attempt, \
         state = 'stored' AS stored, retiring, mac FROM shard_objects WHERE rowid = ?",
    )
    .bind(row)
    .fetch_one(&mut *conn)
    .await?;
    raw.into_live()
}

/// Records what a check of the stored shard `row` found, unless it was
/// replaced or its removal began meanwhile.
pub(super) async fn record_check(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    row: &LiveShard,
    damage: Option<&'static str>,
    now_ms: i64,
) -> Result<(), PoolError> {
    sqlx::query(
        "UPDATE shard_objects SET verified_at_ms = ?, damage = ? \
         WHERE version_id = ? AND host_id = ? AND stripe = ? AND shard_index = ? \
         AND attempt = ? AND state = 'stored' AND retiring = 0",
    )
    .bind(now_ms)
    .bind(damage)
    .bind(version.get())
    .bind(host.get())
    .bind(to_i64(row.shard.stripe)?)
    .bind(i64::from(row.shard.index.get()))
    .bind(row.attempt)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The accounts the owner declared lost.
pub(super) async fn lost_accounts(
    conn: &mut SqliteConnection,
) -> Result<HashSet<AccountId>, PoolError> {
    let ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM accounts WHERE lifecycle = 'declared_lost'")
            .fetch_all(&mut *conn)
            .await?;
    Ok(ids.into_iter().map(AccountId::new).collect())
}

enum ShrinkTo {
    Planned,
    Live,
}

async fn shrink_reservations(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    to: ShrinkTo,
) -> Result<(), PoolError> {
    // Two static statements: sqlx takes string literals only.
    let sql = match to {
        ShrinkTo::Planned => {
            "UPDATE capacity_reservations SET \
             bytes = (SELECT COALESCE(SUM(object_len), 0) FROM shard_objects s \
                      WHERE s.version_id = capacity_reservations.version_id \
                        AND s.account_id = capacity_reservations.account_id \
                        AND s.state = 'planned'), \
             objects = (SELECT COUNT(*) FROM shard_objects s \
                        WHERE s.version_id = capacity_reservations.version_id \
                          AND s.account_id = capacity_reservations.account_id \
                          AND s.state = 'planned') \
             WHERE version_id = ?"
        }
        ShrinkTo::Live => {
            "UPDATE capacity_reservations SET \
             bytes = (SELECT COALESCE(SUM(object_len), 0) FROM shard_objects s \
                      WHERE s.version_id = capacity_reservations.version_id \
                        AND s.account_id = capacity_reservations.account_id \
                        AND s.state IN ('planned', 'stored')), \
             objects = (SELECT COUNT(*) FROM shard_objects s \
                        WHERE s.version_id = capacity_reservations.version_id \
                          AND s.account_id = capacity_reservations.account_id \
                          AND s.state IN ('planned', 'stored')) \
             WHERE version_id = ?"
        }
    };
    sqlx::query(sql)
        .bind(version.get())
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM capacity_reservations WHERE version_id = ? AND objects = 0")
        .bind(version.get())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Marks a host's planned rows after stripe `after` absent (never sent).
pub(super) async fn mark_absent_after(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    after: i64,
) -> Result<(), PoolError> {
    sqlx::query(
        "UPDATE shard_objects SET state = 'absent' \
         WHERE version_id = ? AND host_id = ? AND stripe > ? AND state = 'planned'",
    )
    .bind(version.get())
    .bind(host.get())
    .bind(after)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn staged_versions(
    conn: &mut SqliteConnection,
) -> Result<Vec<FileVersionId>, PoolError> {
    let ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM file_versions WHERE state = 'staged' ORDER BY id")
            .fetch_all(&mut *conn)
            .await?;
    Ok(ids.into_iter().map(FileVersionId::new).collect())
}

/// Abandoned versions with shards that may still exist.
pub(super) async fn abandoned_with_live_shards(
    conn: &mut SqliteConnection,
) -> Result<Vec<FileVersionId>, PoolError> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT s.version_id FROM shard_objects s \
         JOIN file_versions v ON v.id = s.version_id \
         WHERE v.state = 'abandoned' AND s.state IN ('planned', 'stored') \
         ORDER BY s.version_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids.into_iter().map(FileVersionId::new).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(pool: u8, version: u64, salt: u8) -> VersionIdentity {
        VersionIdentity::new(
            PoolId::from_bytes([pool; 16]),
            KeyId::new(1),
            version,
            VersionSalt::from_bytes([salt; 32]),
            100,
            Profile::OneTwo,
            16,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn object_names_are_valid_and_differ_in_every_identity_part() {
        let name = |pool, version, salt, stripe, index| {
            object_name(
                &identity(pool, version, salt),
                stripe,
                ShardIndex::new(index),
            )
            .unwrap_or_else(|e| panic!("{e}"))
            .as_str()
            .to_owned()
        };
        let base = name(1, 7, 2, 0, 0);
        assert_eq!(
            base,
            "cp-01010101010101010101010101010101-v7-02020202-s0-i0"
        );
        // A restored database may reuse a version id: the salt still differs.
        for other in [
            name(9, 7, 2, 0, 0),
            name(1, 8, 2, 0, 0),
            name(1, 7, 3, 0, 0),
            name(1, 7, 2, 1, 0),
            name(1, 7, 2, 0, 1),
        ] {
            assert_ne!(other, base);
        }
        let longest = object_name(
            &identity(0xff, u64::MAX, 0xff),
            u64::MAX,
            ShardIndex::new(4),
        );
        assert!(
            longest.is_ok(),
            "the longest name fits the object-name limit"
        );
    }
}
