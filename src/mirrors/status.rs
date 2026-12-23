//! What the admin pages show about mirrors (M5-4): the open jobs of a file,
//! how many jobs are in each state, and what every host holds of a
//! directory's whole subtree. Metadata only.

use std::collections::BTreeMap;

use sqlx::SqliteConnection;

use super::{JOB_COLUMNS, Job, JobRow, JobState, MirrorError, Mirrors, count};
use crate::hosts::{AccountId, HostId};
use crate::metadata::{BEGIN_READ, in_transaction};
use crate::namespace::{self, NamespacePath, NodeId};

/// A subtree is totalled up to this many entries and shards (k+m per stripe
/// of every current version); a larger one is reported as such.
pub const TOTAL_ENTRIES: i64 = 5_000;
pub const TOTAL_OBJECTS: i64 = 50_000;

/// The totals of a subtree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Below {
    /// One entry per host, by id.
    Counted(Vec<HostBelow>),
    /// More than [`TOTAL_ENTRIES`] or [`TOTAL_OBJECTS`]: not counted.
    TooLarge,
}

/// One host's share of a subtree. Files are those with content, at their
/// current version. Every target file is exactly one of `complete`,
/// `away`, `partial`, and `missing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostBelow {
    pub host: HostId,
    /// Files that target the host, and their logical bytes.
    pub files: u64,
    pub bytes: u64,
    /// Every shard stored and none found damaged, all on accounts opened in this run.
    pub complete: u64,
    pub complete_bytes: u64,
    /// Every shard stored, but some on accounts unavailable in this run.
    pub away: u64,
    pub partial: u64,
    /// No shard stored.
    pub missing: u64,
    /// Files that do not target the host but may have shards there.
    pub leftover: u64,
    /// Entries below with their own include or exclude for the host.
    pub includes: u64,
    pub excludes: u64,
    /// Open jobs of all versions below, and those of them that are blocked.
    pub jobs: u64,
    pub blocked: u64,
}

/// Figures of the whole pool.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolFigures {
    pub files: u64,
    pub folders: u64,
    /// Logical bytes of the current versions.
    pub bytes: u64,
    /// Bytes of the metadata database, without its write-ahead log.
    pub metadata_bytes: u64,
    /// One entry per account, by host and account id.
    pub accounts: Vec<AccountFigures>,
}

/// What is recorded as stored on one account, by this pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountFigures {
    pub account: AccountId,
    pub objects: u64,
    pub bytes: u64,
    /// Those of `objects` that a check found missing or invalid.
    pub damaged: u64,
}

const SUBTREE: &str = "WITH RECURSIVE sub (id) AS ( \
         SELECT ?1 UNION ALL \
         SELECT n.id FROM sub JOIN nodes n ON n.parent_id = sub.id \
         WHERE n.deleted_at_ms IS NULL LIMIT ?2)";

impl Mirrors {
    /// The open jobs of every version of file `node`, by host.
    pub async fn open_jobs_of(&self, node: NodeId) -> Result<Vec<Job>, MirrorError> {
        let sql = format!(
            "SELECT {JOB_COLUMNS} FROM mirror_jobs WHERE version_id IN \
             (SELECT id FROM file_versions WHERE node_id = ?) \
             AND state IN ('queued', 'running', 'blocked') \
             ORDER BY host_id, version_id DESC"
        );
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let rows: Vec<JobRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(node.get())
                    .fetch_all(&mut *conn)
                    .await?;
                rows.into_iter().map(JobRow::into_job).collect()
            },
        )
        .await
    }

    /// How many jobs are in each state; states without jobs are left out.
    pub async fn job_counts(&self) -> Result<Vec<(JobState, u64)>, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let rows: Vec<(String, i64)> =
                    sqlx::query_as("SELECT state, COUNT(*) FROM mirror_jobs GROUP BY state")
                        .fetch_all(&mut *conn)
                        .await?;
                rows.into_iter()
                    .map(|(state, n)| Ok((JobState::parse(&state)?, count(n)?)))
                    .collect()
            },
        )
        .await
    }

    /// Counts the whole pool.
    // shortcut: walks every file and every shard (0.3 s for a million
    // shards), for one page the owner opens. Keep totals if that page is
    // polled.
    pub async fn figures(&self) -> Result<PoolFigures, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let (files, folders, bytes): (i64, i64, i64) = sqlx::query_as(
                    "SELECT COUNT(v.id), COUNT(*) - COUNT(v.id), COALESCE(SUM(v.size_bytes), 0) \
                     FROM nodes n LEFT JOIN file_versions v ON v.id = n.current_version_id \
                     WHERE n.deleted_at_ms IS NULL",
                )
                .fetch_one(&mut *conn)
                .await?;
                let metadata: i64 = sqlx::query_scalar(
                    "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size",
                )
                .fetch_one(&mut *conn)
                .await?;
                let rows: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
                    "SELECT a.id, COUNT(s.account_id), COALESCE(SUM(s.object_len), 0), \
                            COUNT(s.damage) \
                     FROM accounts a LEFT JOIN shard_objects s \
                       ON s.account_id = a.id AND s.state = 'stored' \
                     GROUP BY a.id ORDER BY a.host_id, a.id",
                )
                .fetch_all(&mut *conn)
                .await?;
                let accounts = rows
                    .into_iter()
                    .map(|(account, objects, bytes, damaged)| {
                        Ok(AccountFigures {
                            account: AccountId::new(account),
                            objects: count(objects)?,
                            bytes: count(bytes)?,
                            damaged: count(damaged)?,
                        })
                    })
                    .collect::<Result<_, MirrorError>>()?;
                Ok(PoolFigures {
                    files: count(files)?,
                    folders: count(folders)?,
                    bytes: count(bytes)?,
                    metadata_bytes: count(metadata)?,
                    accounts,
                })
            },
        )
        .await
    }

    /// What every host holds of the entry at `path` and everything below
    /// it, unless that is too much to count for a page.
    pub async fn below(&self, path: &NamespacePath) -> Result<Below, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let node = namespace::node_id_in(conn, path).await?;
                let sql = format!(
                    "{SUBTREE} SELECT COUNT(*), \
                     COALESCE(SUM(c.stripe_count * (c.data_shards + c.parity_shards)), 0) \
                     FROM sub JOIN nodes n ON n.id = sub.id \
                     LEFT JOIN version_content c ON c.version_id = n.current_version_id"
                );
                let (entries, objects): (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(node.get())
                    .bind(TOTAL_ENTRIES + 2)
                    .fetch_one(&mut *conn)
                    .await?;
                // The entry itself is not below itself.
                if entries > TOTAL_ENTRIES + 1 || objects > TOTAL_OBJECTS {
                    return Ok(Below::TooLarge);
                }
                let targets = namespace::effective_targets(conn, node.get()).await?;
                let hosts: Vec<i64> = sqlx::query_scalar("SELECT id FROM hosts ORDER BY id")
                    .fetch_all(&mut *conn)
                    .await?;
                let mut jobs = open_jobs_below(conn, node).await?;
                let mut out = Vec::with_capacity(hosts.len());
                for host in hosts.into_iter().map(HostId::new) {
                    let mut below = self
                        .host_below(conn, node, host, targets.contains(&host))
                        .await?;
                    (below.jobs, below.blocked) = jobs.remove(&host).unwrap_or_default();
                    out.push(below);
                }
                Ok(Below::Counted(out))
            },
        )
        .await
    }

    async fn host_below(
        &self,
        conn: &mut SqliteConnection,
        node: NodeId,
        host: HostId,
        targeted: bool,
    ) -> Result<HostBelow, MirrorError> {
        let accounts: Vec<i64> = sqlx::query_scalar("SELECT id FROM accounts WHERE host_id = ?")
            .bind(host.get())
            .fetch_all(&mut *conn)
            .await?;
        let away: Vec<String> = accounts
            .into_iter()
            .filter(|&id| !self.pool.backends().readable(AccountId::new(id)))
            .map(|id| id.to_string())
            .collect();
        let row: Totals = sqlx::query_as(
            "WITH RECURSIVE sub (id, targeted) AS ( \
                 SELECT ?1, ?2 UNION ALL \
                 SELECT n.id, CASE c.choice WHEN 'include' THEN 1 WHEN 'exclude' THEN 0 \
                              ELSE sub.targeted END \
                 FROM sub JOIN nodes n ON n.parent_id = sub.id \
                 LEFT JOIN mirror_choices c ON c.node_id = n.id AND c.host_id = ?3 \
                 WHERE n.deleted_at_ms IS NULL), \
             files AS ( \
                 SELECT sub.targeted, v.size_bytes AS size, \
                     c.stripe_count * (c.data_shards + c.parity_shards) AS expected, \
                     COUNT(s.version_id) AS held, \
                     COALESCE(SUM(s.state = 'stored' AND s.retiring = 0 AND s.damage IS NULL), 0) AS stored, \
                     COALESCE(SUM(s.state = 'stored' AND s.retiring = 0 AND s.damage IS NULL AND s.account_id IN \
                         (SELECT value FROM json_each(?4))), 0) AS away \
                 FROM sub JOIN nodes n ON n.id = sub.id \
                 JOIN file_versions v ON v.id = n.current_version_id \
                 JOIN version_content c ON c.version_id = v.id \
                 LEFT JOIN shard_objects s ON s.version_id = v.id AND s.host_id = ?3 \
                     AND s.state <> 'absent' \
                 GROUP BY sub.id) \
             SELECT COALESCE(SUM(targeted), 0) AS files, \
                 COALESCE(SUM(targeted * size), 0) AS bytes, \
                 COALESCE(SUM(targeted AND stored = expected AND away = 0), 0) AS complete, \
                 COALESCE(SUM((targeted AND stored = expected AND away = 0) * size), 0) \
                     AS complete_bytes, \
                 COALESCE(SUM(targeted AND stored = expected AND away > 0), 0) AS away, \
                 COALESCE(SUM(targeted AND stored BETWEEN 1 AND expected - 1), 0) AS partial, \
                 COALESCE(SUM(targeted AND stored = 0), 0) AS missing, \
                 COALESCE(SUM(NOT targeted AND held > 0), 0) AS leftover, \
                 (SELECT COUNT(*) FROM sub JOIN mirror_choices c ON c.node_id = sub.id \
                  WHERE sub.id <> ?1 AND c.host_id = ?3 AND c.choice = 'include') AS includes, \
                 (SELECT COUNT(*) FROM sub JOIN mirror_choices c ON c.node_id = sub.id \
                  WHERE sub.id <> ?1 AND c.host_id = ?3 AND c.choice = 'exclude') AS excludes \
             FROM files",
        )
        .bind(node.get())
        .bind(targeted)
        .bind(host.get())
        .bind(format!("[{}]", away.join(",")))
        .fetch_one(&mut *conn)
        .await?;
        Ok(HostBelow {
            host,
            files: count(row.files)?,
            bytes: count(row.bytes)?,
            complete: count(row.complete)?,
            complete_bytes: count(row.complete_bytes)?,
            away: count(row.away)?,
            partial: count(row.partial)?,
            missing: count(row.missing)?,
            leftover: count(row.leftover)?,
            includes: count(row.includes)?,
            excludes: count(row.excludes)?,
            jobs: 0,
            blocked: 0,
        })
    }
}

#[derive(sqlx::FromRow)]
struct Totals {
    files: i64,
    bytes: i64,
    complete: i64,
    complete_bytes: i64,
    away: i64,
    partial: i64,
    missing: i64,
    leftover: i64,
    includes: i64,
    excludes: i64,
}

/// Per host, the open and the blocked jobs of all versions at or below
/// `node`, whose subtree is known to be small.
async fn open_jobs_below(
    conn: &mut SqliteConnection,
    node: NodeId,
) -> Result<BTreeMap<HostId, (u64, u64)>, MirrorError> {
    let sql = format!(
        "{SUBTREE} SELECT j.host_id, COUNT(*), SUM(j.state = 'blocked') \
         FROM sub JOIN file_versions v ON v.node_id = sub.id \
         JOIN mirror_jobs j ON j.version_id = v.id \
         WHERE j.state IN ('queued', 'running', 'blocked') GROUP BY j.host_id"
    );
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(node.get())
        .bind(-1)
        .fetch_all(&mut *conn)
        .await?;
    rows.into_iter()
        .map(|(host, open, blocked)| Ok((HostId::new(host), (count(open)?, count(blocked)?))))
        .collect()
}
