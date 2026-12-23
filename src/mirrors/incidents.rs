//! Incidents (M6-7, ADR 0014 section 8): one record for each outage of an
//! account, and a single one while a whole host is out. They only inform the
//! owner. Nothing reads them to repair, move, or give up anything.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::SqliteConnection;

use super::{MirrorError, Mirrors, count};
use crate::hosts::{AccountId, HostId};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};

/// Hours an outage lasts before it is an alert.
pub const ALERT_HOURS: std::ops::RangeInclusive<u32> = 1..=720;

const HOUR_MS: i64 = 3600 * 1000;
/// An outage this soon after the last one continues its incident.
const SAME_INCIDENT_MS: i64 = HOUR_MS;
/// The accounts of a host come back one after the other. One still out this
/// long after its host's outage ended gets an incident of its own.
const HOST_RETURNS_MS: i64 = 15 * 60 * 1000;
/// Ended incidents are kept this long.
const KEEP_MS: i64 = 90 * 24 * HOUR_MS;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incident {
    pub id: i64,
    pub host: HostId,
    pub host_label: String,
    /// The account and its label; `None` for the whole host.
    pub account: Option<(AccountId, String)>,
    pub problem: String,
    pub first_at_ms: i64,
    /// Start of the present or latest outage.
    pub since_ms: i64,
    pub occurrences: u64,
    /// The last failure that was seen.
    pub last_at_ms: i64,
    pub next_try_at_ms: Option<i64>,
    /// The outage lasts, or lasted, longer than the owner's limit.
    pub alerted: bool,
    pub ended_at_ms: Option<i64>,
}

/// One outage as it is now.
#[derive(Clone, Debug)]
struct Outage {
    /// `None` if only this run knows of it.
    since: Option<i64>,
    last: Option<i64>,
    next: Option<i64>,
    problem: String,
}

/// An incident's scope: a host and one of its accounts, or 0 for all.
type Scope = (i64, i64);

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    host_id: i64,
    host_label: String,
    account_id: Option<i64>,
    account_label: Option<String>,
    problem: String,
    first_at_ms: i64,
    since_ms: i64,
    occurrences: i64,
    last_at_ms: i64,
    next_try_at_ms: Option<i64>,
    alerted_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
}

const SELECT: &str = "SELECT i.id, i.host_id, h.label AS host_label, i.account_id, \
    a.label AS account_label, i.problem, i.first_at_ms, i.since_ms, i.occurrences, \
    i.last_at_ms, i.next_try_at_ms, i.alerted_at_ms, i.ended_at_ms \
    FROM incidents i JOIN hosts h ON h.id = i.host_id \
    LEFT JOIN accounts a ON a.id = i.account_id";

impl Row {
    fn into_incident(self) -> Result<Incident, MirrorError> {
        Ok(Incident {
            id: self.id,
            host: HostId::new(self.host_id),
            host_label: self.host_label,
            account: self
                .account_id
                .map(|id| (AccountId::new(id), self.account_label.unwrap_or_default())),
            problem: self.problem,
            first_at_ms: self.first_at_ms,
            since_ms: self.since_ms,
            occurrences: count(self.occurrences)?,
            last_at_ms: self.last_at_ms,
            next_try_at_ms: self.next_try_at_ms,
            alerted: self.alerted_at_ms.is_some(),
            ended_at_ms: self.ended_at_ms,
        })
    }
}

impl Mirrors {
    /// Brings the incidents up to date with what is known of the accounts
    /// now. Returns those that became an alert.
    pub async fn update_incidents(&self, now_ms: i64) -> Result<Vec<Incident>, MirrorError> {
        let out = self.accounts_out();
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| update(conn, out, now_ms).await,
        )
        .await
    }

    /// The accounts that cannot be used, as this run knows them.
    fn accounts_out(&self) -> BTreeMap<i64, Outage> {
        let backends = self.pool.backends();
        let mut out: BTreeMap<i64, Outage> = backends
            .unavailable()
            .into_iter()
            .map(|(account, reason)| {
                let outage = Outage {
                    since: None,
                    last: None,
                    next: None,
                    problem: format!("not opened: {reason}"),
                };
                (account.get(), outage)
            })
            .collect();
        for (account, health) in backends.health().iter().flat_map(|h| h.statuses()) {
            if let Some(problem) = health.problem() {
                let outage = Outage {
                    since: health.out_since_ms,
                    last: health.last_failure_at_ms,
                    next: health.next_probe_at_ms,
                    problem,
                };
                out.insert(account.get(), outage);
            }
        }
        out
    }

    /// The open incidents, then the latest `ended` ones.
    pub async fn incidents(&self, ended: u32) -> Result<Vec<Incident>, MirrorError> {
        let sql = format!(
            "SELECT * FROM ({SELECT} WHERE i.ended_at_ms IS NULL ORDER BY i.since_ms, i.id) \
             UNION ALL SELECT * FROM ({SELECT} WHERE i.ended_at_ms IS NOT NULL \
             ORDER BY i.ended_at_ms DESC, i.id DESC LIMIT ?)"
        );
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(ended)
                    .fetch_all(&mut *conn)
                    .await?;
                rows.into_iter().map(Row::into_incident).collect()
            },
        )
        .await
    }

    /// Hours an outage lasts before it is an alert.
    pub async fn alert_hours(&self) -> Result<u32, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| alert_hours(conn).await,
        )
        .await
    }

    pub async fn set_alert_hours(&self, hours: u32) -> Result<(), MirrorError> {
        if !ALERT_HOURS.contains(&hours) {
            return Err(MirrorError::InvalidAlertHours);
        }
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                sqlx::query("UPDATE upkeep_settings SET outage_alert_hours = ?")
                    .bind(hours)
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, MirrorError>(())
            },
        )
        .await
    }
}

async fn alert_hours(conn: &mut SqliteConnection) -> Result<u32, MirrorError> {
    let hours: i64 = sqlx::query_scalar("SELECT outage_alert_hours FROM upkeep_settings")
        .fetch_one(conn)
        .await?;
    u32::try_from(hours).map_err(|_| MirrorError::Corrupt(format!("alert hours {hours}")))
}

async fn update(
    conn: &mut SqliteConnection,
    mut out: BTreeMap<i64, Outage>,
    now: i64,
) -> Result<Vec<Incident>, MirrorError> {
    let in_use: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT host_id, id FROM accounts WHERE lifecycle IN ('active', 'disabled', 'draining')",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut hosts: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for (host, account) in in_use {
        hosts.entry(host).or_default().push(account);
    }
    let open: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE i.ended_at_ms IS NULL"
    )))
    .fetch_all(&mut *conn)
    .await?;
    let mut open: BTreeMap<Scope, Row> = open
        .into_iter()
        .map(|row| ((row.host_id, row.account_id.unwrap_or(0)), row))
        .collect();

    let mut wanted: BTreeMap<Scope, Outage> = BTreeMap::new();
    for (&host, accounts) in &hosts {
        let whole = accounts.len() > 1 && accounts.iter().all(|a| out.contains_key(a));
        if whole {
            wanted.insert((host, 0), whole_host(accounts, &out));
        }
        for &account in accounts {
            let scope = (host, account);
            // Part of the host's outage, unless it was an alert before.
            if whole && open.get(&scope).is_none_or(|i| i.alerted_at_ms.is_none()) {
                if let Some(absorbed) = open.remove(&scope) {
                    sqlx::query("DELETE FROM incidents WHERE id = ?")
                        .bind(absorbed.id)
                        .execute(&mut *conn)
                        .await?;
                }
            } else if let Some(outage) = out.remove(&account) {
                wanted.insert(scope, outage);
            }
        }
    }

    // First, so that a host's end is known for its accounts.
    for (scope, ended) in &open {
        if !wanted.contains_key(scope) {
            sqlx::query("UPDATE incidents SET ended_at_ms = ?, next_try_at_ms = NULL WHERE id = ?")
                .bind(now)
                .bind(ended.id)
                .execute(&mut *conn)
                .await?;
        }
    }
    for (scope, outage) in wanted {
        match open.remove(&scope) {
            Some(row) => keep(conn, &row, &outage).await?,
            None if host_returning(conn, scope, &outage, now).await? => {}
            None => begin(conn, scope, &outage, now).await?,
        }
    }
    sqlx::query("DELETE FROM incidents WHERE ended_at_ms < ?")
        .bind(now - KEEP_MS)
        .execute(&mut *conn)
        .await?;

    let limit = now - i64::from(alert_hours(conn).await?) * HOUR_MS;
    let due: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE i.ended_at_ms IS NULL AND i.alerted_at_ms IS NULL AND i.since_ms <= ? \
         ORDER BY i.id"
    )))
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    let mut alerts = Vec::with_capacity(due.len());
    for mut row in due {
        sqlx::query("UPDATE incidents SET alerted_at_ms = ? WHERE id = ?")
            .bind(now)
            .bind(row.id)
            .execute(&mut *conn)
            .await?;
        row.alerted_at_ms = Some(now);
        alerts.push(row.into_incident()?);
    }
    Ok(alerts)
}

/// The one outage of a host whose `accounts` are all in `out`. It began
/// when the last of them went out.
fn whole_host(accounts: &[i64], out: &BTreeMap<i64, Outage>) -> Outage {
    let all = || accounts.iter().filter_map(|a| out.get(a));
    let problems: BTreeSet<&str> = all().map(|o| o.problem.as_str()).collect();
    let problems: Vec<&str> = problems.into_iter().collect();
    Outage {
        since: all().filter_map(|o| o.since).max(),
        last: all().filter_map(|o| o.last).max(),
        next: all().filter_map(|o| o.next).min(),
        problem: format!("all {} accounts: {}", accounts.len(), problems.join("; ")),
    }
}

/// Updates the open incident `row`. Another start is another outage: the
/// account answered in between, unseen.
async fn keep(conn: &mut SqliteConnection, row: &Row, outage: &Outage) -> Result<(), MirrorError> {
    let since = outage.since.unwrap_or(row.since_ms);
    let last = outage.last.unwrap_or(row.last_at_ms).max(since);
    let again = since > row.since_ms;
    if !again
        && last == row.last_at_ms
        && outage.next == row.next_try_at_ms
        && outage.problem == row.problem
    {
        return Ok(());
    }
    sqlx::query(
        "UPDATE incidents SET problem = ?1, since_ms = MAX(since_ms, ?2), \
         occurrences = occurrences + ?3, last_at_ms = ?4, next_try_at_ms = ?5, \
         alerted_at_ms = CASE ?3 WHEN 0 THEN alerted_at_ms END WHERE id = ?6",
    )
    .bind(&outage.problem)
    .bind(since)
    .bind(again)
    .bind(last)
    .bind(outage.next)
    .bind(row.id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether an account's `outage` is what is left of its host's, which has
/// just ended.
async fn host_returning(
    conn: &mut SqliteConnection,
    (host, account): Scope,
    outage: &Outage,
    now: i64,
) -> Result<bool, MirrorError> {
    if account == 0 {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM incidents WHERE host_id = ?1 AND account_id IS NULL \
         AND ended_at_ms > ?2 AND ended_at_ms >= ?3)",
    )
    .bind(host)
    .bind(now - HOST_RETURNS_MS)
    .bind(outage.since.unwrap_or(0))
    .fetch_one(conn)
    .await?)
}

/// Opens an incident, or the one of the same scope that ended just now.
async fn begin(
    conn: &mut SqliteConnection,
    (host, account): Scope,
    outage: &Outage,
    now: i64,
) -> Result<(), MirrorError> {
    let since = outage.since.unwrap_or(now);
    let last = outage.last.unwrap_or(now).max(since);
    let account = (account != 0).then_some(account);
    let reopened = sqlx::query(
        "UPDATE incidents SET problem = ?1, since_ms = ?2, occurrences = occurrences + 1, \
         last_at_ms = ?3, next_try_at_ms = ?4, alerted_at_ms = NULL, ended_at_ms = NULL \
         WHERE id = (SELECT id FROM incidents WHERE host_id = ?5 AND account_id IS ?6 \
                     AND ended_at_ms >= ?7 ORDER BY ended_at_ms DESC, id DESC LIMIT 1)",
    )
    .bind(&outage.problem)
    .bind(since)
    .bind(last)
    .bind(outage.next)
    .bind(host)
    .bind(account)
    .bind(now - SAME_INCIDENT_MS)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if reopened == 0 {
        sqlx::query(
            "INSERT INTO incidents (host_id, account_id, problem, first_at_ms, since_ms, \
             last_at_ms, next_try_at_ms) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)",
        )
        .bind(host)
        .bind(account)
        .bind(&outage.problem)
        .bind(since)
        .bind(last)
        .bind(outage.next)
        .execute(conn)
        .await?;
    }
    Ok(())
}
