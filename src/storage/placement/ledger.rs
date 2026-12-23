//! Durable capacity bookkeeping: the latest observation per account and the
//! reservations of staged versions.
//!
//! [`CapacityLedger::reserve`] reads observations and outstanding
//! reservations, plans every requested host, and records the placed hosts'
//! reservations in one `BEGIN IMMEDIATE` transaction. Concurrent reservations
//! therefore never overcommit an account. Blocked hosts reserve nothing; the
//! caller sees why.
//!
//! Observations come from backend quota probes and can be stale. When an
//! upload settles, its reservation moves into the observed usage until the
//! next probe replaces the observation.

use std::collections::HashSet;

use sqlx::{SqliteConnection, SqlitePool};

use super::{
    AccountCandidate, Blocked, CapacityObservation, HostPlan, Placement, PlacementPolicy, Purpose,
    StripeNeed, StripeSizes, free_bytes, plan_host, plan_missing,
};
use crate::hosts::{AccountId, Capabilities, HostId, Lifecycle, Limit, Quota, Usage};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, MetadataStore, TransactionError, in_transaction};
use crate::namespace::FileVersionId;
use crate::storage::format::{FormatError, VersionIdentity};

/// Space held for one staged version on one account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reservation {
    pub version: FileVersionId,
    pub account: AccountId,
    pub bytes: u64,
    pub objects: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum PlacementError {
    #[error("file version {0:?} does not exist")]
    VersionNotFound(FileVersionId),
    #[error("file version {0:?} is not staged")]
    VersionNotStaged(FileVersionId),
    #[error(
        "file version {version:?} has {size} bytes, but the format identity says {plaintext_len}"
    )]
    VersionSizeMismatch {
        version: FileVersionId,
        size: u64,
        plaintext_len: u64,
    },
    #[error("file version {0:?} already has reservations")]
    AlreadyReserved(FileVersionId),
    #[error("file version {version:?} has no reservation on account {account:?}")]
    NoReservation {
        version: FileVersionId,
        account: AccountId,
    },
    #[error("host {0:?} does not exist")]
    HostNotFound(HostId),
    #[error("host {0:?} was requested more than once")]
    DuplicateHost(HostId),
    #[error("account {0:?} does not exist")]
    AccountNotFound(AccountId),
    #[error("value {0} is too large to store")]
    TooLarge(u64),
    #[error("storage format: {0}")]
    Format(#[from] FormatError),
    #[error("system clock is before the Unix epoch or out of range")]
    Clock,
    #[error("metadata database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("metadata is inconsistent: {0}")]
    Corrupt(String),
    #[error("{original} (rollback also failed: {rollback})")]
    RollbackFailed {
        original: Box<PlacementError>,
        rollback: sqlx::Error,
    },
}

impl TransactionError for PlacementError {
    fn rollback_failed(original: Self, rollback: sqlx::Error) -> Self {
        Self::RollbackFailed {
            original: Box::new(original),
            rollback,
        }
    }
}

fn to_i64(value: u64) -> Result<i64, PlacementError> {
    i64::try_from(value).map_err(|_| PlacementError::TooLarge(value))
}

fn to_u64(value: i64, what: &str) -> Result<u64, PlacementError> {
    u64::try_from(value).map_err(|_| PlacementError::Corrupt(format!("negative {what}")))
}

fn limit_to_sql(limit: Limit) -> Result<(&'static str, Option<i64>), PlacementError> {
    Ok(match limit {
        Limit::Unknown => ("unknown", None),
        Limit::Unlimited => ("unlimited", None),
        Limit::Finite(v) => ("finite", Some(to_i64(v)?)),
    })
}

fn limit_from_sql(kind: &str, value: Option<i64>) -> Result<Limit, PlacementError> {
    match (kind, value) {
        ("unknown", None) => Ok(Limit::Unknown),
        ("unlimited", None) => Ok(Limit::Unlimited),
        ("finite", Some(v)) => Ok(Limit::Finite(to_u64(v, "limit")?)),
        _ => Err(PlacementError::Corrupt(format!("limit {kind:?} {value:?}"))),
    }
}

#[derive(sqlx::FromRow)]
struct CandidateRow {
    id: i64,
    lifecycle: String,
    observed_at_ms: Option<i64>,
    bytes_used: Option<i64>,
    bytes_limit_kind: Option<String>,
    bytes_limit: Option<i64>,
    objects_used: Option<i64>,
    objects_limit_kind: Option<String>,
    objects_limit: Option<i64>,
    max_object_kind: Option<String>,
    max_object_bytes: Option<i64>,
    reserved_bytes: i64,
    reserved_objects: i64,
}

impl CandidateRow {
    fn into_candidate(
        self,
        unavailable: &HashSet<AccountId>,
    ) -> Result<AccountCandidate, PlacementError> {
        let account = AccountId::new(self.id);
        let lifecycle = Lifecycle::parse(&self.lifecycle)
            .ok_or_else(|| PlacementError::Corrupt(format!("lifecycle {:?}", self.lifecycle)))?;
        let capacity = match (
            self.observed_at_ms,
            self.bytes_used,
            self.bytes_limit_kind,
            self.objects_used,
            self.objects_limit_kind,
            self.max_object_kind,
        ) {
            (
                Some(at),
                Some(bytes_used),
                Some(bytes_kind),
                Some(objects_used),
                Some(objects_kind),
                Some(max_kind),
            ) => Some(CapacityObservation {
                bytes: Usage {
                    used: to_u64(bytes_used, "usage")?,
                    limit: limit_from_sql(&bytes_kind, self.bytes_limit)?,
                },
                objects: Usage {
                    used: to_u64(objects_used, "usage")?,
                    limit: limit_from_sql(&objects_kind, self.objects_limit)?,
                },
                max_object_bytes: limit_from_sql(&max_kind, self.max_object_bytes)?,
                observed_at_ms: at,
            }),
            (None, ..) => None,
            _ => return Err(PlacementError::Corrupt("partial capacity row".into())),
        };
        Ok(AccountCandidate {
            account,
            lifecycle,
            available: !unavailable.contains(&account),
            capacity,
            reserved_bytes: to_u64(self.reserved_bytes, "reservation")?,
            reserved_objects: to_u64(self.reserved_objects, "reservation")?,
        })
    }
}

async fn host_candidates(
    conn: &mut SqliteConnection,
    host: HostId,
    unavailable: &HashSet<AccountId>,
) -> Result<Vec<AccountCandidate>, PlacementError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM hosts WHERE id = ?")
        .bind(host.get())
        .fetch_optional(&mut *conn)
        .await?;
    if exists.is_none() {
        return Err(PlacementError::HostNotFound(host));
    }
    let rows: Vec<CandidateRow> = sqlx::query_as(
        "SELECT a.id, a.lifecycle, c.observed_at_ms, c.bytes_used, c.bytes_limit_kind, \
         c.bytes_limit, c.objects_used, c.objects_limit_kind, c.objects_limit, \
         c.max_object_kind, c.max_object_bytes, \
         COALESCE((SELECT SUM(r.bytes) FROM capacity_reservations r \
                   WHERE r.account_id = a.id), 0) AS reserved_bytes, \
         COALESCE((SELECT SUM(r.objects) FROM capacity_reservations r \
                   WHERE r.account_id = a.id), 0) AS reserved_objects \
         FROM accounts a LEFT JOIN account_capacity c ON c.account_id = a.id \
         WHERE a.host_id = ? ORDER BY a.id",
    )
    .bind(host.get())
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|row| row.into_candidate(unavailable))
        .collect()
}

/// What to plan: a staged version, the hosts that should hold it, and the
/// accounts currently known to be unavailable.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReserveRequest<'a> {
    pub(crate) version: FileVersionId,
    pub(crate) identity: &'a VersionIdentity,
    pub(crate) hosts: &'a [HostId],
    pub(crate) unavailable: &'a HashSet<AccountId>,
    pub(crate) purpose: Purpose,
    pub(crate) policy: PlacementPolicy,
}

/// Plans the request's hosts and records the placed hosts' reservations,
/// inside the caller's write transaction (M1b-4 adds its shard rows to the
/// same transaction).
pub(crate) async fn reserve_in(
    conn: &mut SqliteConnection,
    request: ReserveRequest<'_>,
    now_ms: i64,
) -> Result<Vec<HostPlan>, PlacementError> {
    let ReserveRequest {
        version,
        identity,
        hosts,
        unavailable,
        purpose,
        policy,
    } = request;
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT state, size_bytes FROM file_versions WHERE id = ?")
            .bind(version.get())
            .fetch_optional(&mut *conn)
            .await?;
    let (state, size) = row.ok_or(PlacementError::VersionNotFound(version))?;
    if state != "staged" {
        return Err(PlacementError::VersionNotStaged(version));
    }
    let size = to_u64(size, "size")?;
    if size != identity.plaintext_len() {
        return Err(PlacementError::VersionSizeMismatch {
            version,
            size,
            plaintext_len: identity.plaintext_len(),
        });
    }
    let existing: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM capacity_reservations WHERE version_id = ?")
            .bind(version.get())
            .fetch_one(&mut *conn)
            .await?;
    if existing > 0 {
        return Err(PlacementError::AlreadyReserved(version));
    }
    let mut seen = HashSet::new();
    for host in hosts {
        if !seen.insert(*host) {
            return Err(PlacementError::DuplicateHost(*host));
        }
    }

    let sizes = StripeSizes::of(identity)?;
    let mut plans = Vec::with_capacity(hosts.len());
    for &host in hosts {
        let candidates = host_candidates(conn, host, unavailable).await?;
        let plan = plan_host(
            host,
            &candidates,
            identity.profile(),
            sizes,
            purpose,
            policy,
        );
        if let Ok(placement) = &plan.outcome {
            insert_reservations(conn, version, placement, now_ms).await?;
        }
        plans.push(plan);
    }
    Ok(plans)
}

/// Plans and reserves the shards `needs` names on `host` for a committed
/// version (ADR 0013 sections 3 and 4). The caller holds the version's
/// running mirror job for `host` and has checked that no shard with an
/// unknown outcome is left there: earlier reservations of the version on
/// the host's accounts are replaced. A whole new copy leaves the repair
/// headroom free, as a write does; filling gaps may use it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reserve_mirror_in(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    identity: &VersionIdentity,
    host: HostId,
    needs: Option<Vec<StripeNeed>>,
    unavailable: &HashSet<AccountId>,
    policy: PlacementPolicy,
    now_ms: i64,
) -> Result<Result<Placement, Blocked>, PlacementError> {
    sqlx::query(
        "DELETE FROM capacity_reservations WHERE version_id = ? \
         AND account_id IN (SELECT id FROM accounts WHERE host_id = ?)",
    )
    .bind(version.get())
    .bind(host.get())
    .execute(&mut *conn)
    .await?;
    let candidates = host_candidates(conn, host, unavailable).await?;
    let outcome = match needs {
        Some(needs) => plan_missing(&candidates, identity.profile().total_shards(), needs),
        None => {
            plan_host(
                host,
                &candidates,
                identity.profile(),
                StripeSizes::of(identity)?,
                Purpose::Write,
                policy,
            )
            .outcome
        }
    };
    if let Ok(placement) = &outcome {
        insert_reservations(conn, version, placement, now_ms).await?;
    }
    Ok(outcome)
}

/// Where `needs` would go on `host` now; reserves nothing.
pub(crate) async fn plan_missing_in(
    conn: &mut SqliteConnection,
    host: HostId,
    unavailable: &HashSet<AccountId>,
    total_shards: u8,
    needs: Vec<StripeNeed>,
) -> Result<Result<Placement, Blocked>, PlacementError> {
    let candidates = host_candidates(conn, host, unavailable).await?;
    Ok(plan_missing(&candidates, total_shards, needs))
}

/// What a host could take now, for a preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HostRoom {
    /// Accounts that may take new shards at all.
    pub(crate) accounts: usize,
    /// Free bytes on them outside the repair headroom; `u64::MAX` if any
    /// is unlimited.
    pub(crate) bytes: u64,
}

pub(crate) async fn host_room(
    conn: &mut SqliteConnection,
    host: HostId,
    unavailable: &HashSet<AccountId>,
    policy: PlacementPolicy,
) -> Result<HostRoom, PlacementError> {
    let rooms: Vec<u64> = host_candidates(conn, host, unavailable)
        .await?
        .iter()
        .filter_map(|c| free_bytes(c, policy))
        .collect();
    Ok(HostRoom {
        accounts: rooms.len(),
        bytes: rooms.into_iter().fold(0, u64::saturating_add),
    })
}

async fn insert_reservations(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    placement: &Placement,
    now_ms: i64,
) -> Result<(), PlacementError> {
    for total in &placement.totals {
        sqlx::query(
            "INSERT INTO capacity_reservations \
             (version_id, account_id, bytes, objects, created_at_ms) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(version.get())
        .bind(total.account.get())
        .bind(to_i64(total.bytes)?)
        .bind(to_i64(total.objects)?)
        .bind(now_ms)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Capacity observations and reservations over a [`MetadataStore`].
#[derive(Debug, Clone)]
pub struct CapacityLedger {
    writer: SqlitePool,
    reader: SqlitePool,
}

impl CapacityLedger {
    pub fn new(store: &MetadataStore) -> Self {
        Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
        }
    }

    /// For a caller that only records.
    pub(crate) fn from_writer(writer: &SqlitePool) -> Self {
        Self {
            writer: writer.clone(),
            reader: writer.clone(),
        }
    }

    /// Stores an account's latest quota and capabilities, replacing the
    /// previous observation.
    pub async fn record(
        &self,
        account: AccountId,
        quota: &Quota,
        capabilities: &Capabilities,
    ) -> Result<(), PlacementError> {
        let now = crate::clock::unix_now_ms().ok_or(PlacementError::Clock)?;
        let (bytes_kind, bytes_limit) = limit_to_sql(quota.bytes.limit)?;
        let (objects_kind, objects_limit) = limit_to_sql(quota.objects.limit)?;
        let (max_kind, max_bytes) = limit_to_sql(capabilities.max_object_bytes)?;
        let bytes_used = to_i64(quota.bytes.used)?;
        let objects_used = to_i64(quota.objects.used)?;
        in_transaction(&self.writer, BEGIN_WRITE, async |conn: &mut SqliteConnection| {
            let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM accounts WHERE id = ?")
                .bind(account.get())
                .fetch_optional(&mut *conn)
                .await?;
            if exists.is_none() {
                return Err(PlacementError::AccountNotFound(account));
            }
            sqlx::query(
                "INSERT INTO account_capacity (account_id, observed_at_ms, bytes_used, \
                 bytes_limit_kind, bytes_limit, objects_used, objects_limit_kind, objects_limit, \
                 max_object_kind, max_object_bytes) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (account_id) DO UPDATE SET observed_at_ms = excluded.observed_at_ms, \
                 bytes_used = excluded.bytes_used, bytes_limit_kind = excluded.bytes_limit_kind, \
                 bytes_limit = excluded.bytes_limit, objects_used = excluded.objects_used, \
                 objects_limit_kind = excluded.objects_limit_kind, \
                 objects_limit = excluded.objects_limit, max_object_kind = excluded.max_object_kind, \
                 max_object_bytes = excluded.max_object_bytes",
            )
            .bind(account.get())
            .bind(now)
            .bind(bytes_used)
            .bind(bytes_kind)
            .bind(bytes_limit)
            .bind(objects_used)
            .bind(objects_kind)
            .bind(objects_limit)
            .bind(max_kind)
            .bind(max_bytes)
            .execute(&mut *conn)
            .await?;
            Ok(())
        })
        .await
    }

    /// Placement inputs of one host's accounts, in account-id order.
    pub async fn candidates(
        &self,
        host: HostId,
        unavailable: &HashSet<AccountId>,
    ) -> Result<Vec<AccountCandidate>, PlacementError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| host_candidates(conn, host, unavailable).await,
        )
        .await
    }

    /// Plans every host for a staged version and reserves space on the
    /// placed ones, atomically. Returns one plan per requested host, in order.
    pub async fn reserve(
        &self,
        version: FileVersionId,
        identity: &VersionIdentity,
        hosts: &[HostId],
        unavailable: &HashSet<AccountId>,
        purpose: Purpose,
        policy: PlacementPolicy,
    ) -> Result<Vec<HostPlan>, PlacementError> {
        let now = crate::clock::unix_now_ms().ok_or(PlacementError::Clock)?;
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let request = ReserveRequest {
                    version,
                    identity,
                    hosts,
                    unavailable,
                    purpose,
                    policy,
                };
                reserve_in(conn, request, now).await
            },
        )
        .await
    }

    /// Outstanding reservations of a version, in account-id order.
    pub async fn reservations(
        &self,
        version: FileVersionId,
    ) -> Result<Vec<Reservation>, PlacementError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
                    "SELECT account_id, bytes, objects FROM capacity_reservations \
                 WHERE version_id = ? ORDER BY account_id",
                )
                .bind(version.get())
                .fetch_all(&mut *conn)
                .await?;
                rows.into_iter()
                    .map(|(account, bytes, objects)| {
                        Ok(Reservation {
                            version,
                            account: AccountId::new(account),
                            bytes: to_u64(bytes, "reservation")?,
                            objects: to_u64(objects, "reservation")?,
                        })
                    })
                    .collect()
            },
        )
        .await
    }

    /// Drops every reservation of a version (for example when it is
    /// abandoned). Returns how many were released.
    pub async fn release(&self, version: FileVersionId) -> Result<u64, PlacementError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                Ok(
                    sqlx::query("DELETE FROM capacity_reservations WHERE version_id = ?")
                        .bind(version.get())
                        .execute(&mut *conn)
                        .await?
                        .rows_affected(),
                )
            },
        )
        .await
    }

    /// Converts a reservation into observed usage once its shards are
    /// stored, so the space stays counted until the next quota probe.
    pub async fn settle(
        &self,
        version: FileVersionId,
        account: AccountId,
    ) -> Result<Reservation, PlacementError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                let row: Option<(i64, i64)> = sqlx::query_as(
                    "DELETE FROM capacity_reservations WHERE version_id = ? AND account_id = ? \
                 RETURNING bytes, objects",
                )
                .bind(version.get())
                .bind(account.get())
                .fetch_optional(&mut *conn)
                .await?;
                let (bytes, objects) =
                    row.ok_or(PlacementError::NoReservation { version, account })?;
                sqlx::query(
                    "UPDATE account_capacity SET bytes_used = bytes_used + ?, \
                 objects_used = objects_used + ? WHERE account_id = ?",
                )
                .bind(bytes)
                .bind(objects)
                .bind(account.get())
                .execute(&mut *conn)
                .await?;
                Ok(Reservation {
                    version,
                    account,
                    bytes: to_u64(bytes, "reservation")?,
                    objects: to_u64(objects, "reservation")?,
                })
            },
        )
        .await
    }
}
