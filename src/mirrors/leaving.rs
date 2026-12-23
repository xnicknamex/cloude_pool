//! Draining an account and declaring one lost (M6-5, ADR 0014 section 6).
//! Both are explicit owner actions; an outage leads to neither. The
//! reconciler queues a move for every version with shards on a leaving
//! account, and [`Pool::relocate`](crate::storage::pool::Pool::relocate)
//! carries it out.

use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use super::{MirrorError, Mirrors, PreviewToken, SCAN_BATCH, count, now_ms};
use crate::hosts::{AccountId, HostId, Lifecycle};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace::{self, Actor};
use crate::storage::pool::{DrainRoom, LossImpact};

/// What draining an account would do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrainPreview {
    pub account: AccountId,
    pub room: DrainRoom,
    /// Backups are stored on the account; a drain does not move them.
    pub holds_backups: bool,
}

/// What declaring an account lost would do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LossPreview {
    pub account: AccountId,
    pub impact: LossImpact,
    pub holds_backups: bool,
    pub token: PreviewToken,
}

/// How far an account's leaving is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leaving {
    /// Declared lost, rather than draining.
    pub lost: bool,
    pub paused: bool,
    pub since_ms: i64,
    /// Objects still to be moved, and others that may still be there.
    pub to_move: u64,
    pub others: u64,
}

impl Mirrors {
    pub async fn drain_preview(&self, account: AccountId) -> Result<DrainPreview, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                lifecycle(conn, account).await?;
                Ok(DrainPreview {
                    account,
                    room: self.pool.drain_room(conn, account).await?,
                    holds_backups: holds_backups(conn, account).await?,
                })
            },
        )
        .await
    }

    /// Starts to empty `account`: it gets no new data, and its shards move
    /// to other accounts of its host. Refused unless all of them have a
    /// place now.
    pub async fn start_drain(
        &self,
        account: AccountId,
        actor: &Actor<'_>,
    ) -> Result<(), MirrorError> {
        let now = now_ms()?;
        self.change(actor, async |conn: &mut SqliteConnection| {
            let from = [Lifecycle::Active, Lifecycle::Disabled];
            require(conn, account, &from, "drained").await?;
            let room = self.pool.drain_room(conn, account).await?;
            if let Some(reason) = room.reason {
                return Err(MirrorError::DrainBlocked(reason));
            }
            set_lifecycle(conn, account, Lifecycle::Draining).await?;
            sqlx::query(
                "INSERT INTO account_leaving (account_id, reason, since_ms) \
                 VALUES (?, 'drain', ?)",
            )
            .bind(account.get())
            .bind(now)
            .execute(&mut *conn)
            .await?;
            Ok(())
        })
        .await
    }

    /// Pauses or resumes a drain. A move that is running stops before it
    /// replaces another shard; what has moved stays moved.
    pub async fn set_drain_paused(
        &self,
        account: AccountId,
        paused: bool,
        actor: &Actor<'_>,
    ) -> Result<(), MirrorError> {
        let now = now_ms()?;
        self.change(actor, async |conn: &mut SqliteConnection| {
            let action = if paused { "paused" } else { "resumed" };
            require(conn, account, &[Lifecycle::Draining], action).await?;
            sqlx::query(
                "UPDATE account_leaving SET paused = ?1, since_ms = ?2 \
                 WHERE account_id = ?3 AND paused <> ?1",
            )
            .bind(paused)
            .bind(now)
            .bind(account.get())
            .execute(&mut *conn)
            .await?;
            Ok(())
        })
        .await
    }

    /// Ends a drain: the account is active again and keeps what is left.
    pub async fn stop_drain(
        &self,
        account: AccountId,
        actor: &Actor<'_>,
    ) -> Result<(), MirrorError> {
        self.change(actor, async |conn: &mut SqliteConnection| {
            require(conn, account, &[Lifecycle::Draining], "used again").await?;
            stay(conn, account).await
        })
        .await
    }

    pub async fn loss_preview(&self, account: AccountId) -> Result<LossPreview, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| self.plan_loss(conn, account).await,
        )
        .await
    }

    async fn plan_loss(
        &self,
        conn: &mut SqliteConnection,
        account: AccountId,
    ) -> Result<LossPreview, MirrorError> {
        lifecycle(conn, account).await?;
        let impact = self.pool.loss_impact(conn, account).await?;
        let mut hash = Sha256::new();
        hash.update(account.get().to_le_bytes());
        for version in &impact.unreadable {
            hash.update(version.get().to_le_bytes());
        }
        Ok(LossPreview {
            account,
            impact,
            holds_backups: holds_backups(conn, account).await?,
            token: PreviewToken(hash.finalize().into()),
        })
    }

    /// Declares `account` lost: it is not used or asked again, nothing on
    /// it counts, and its shards are stored again elsewhere as far as the
    /// others allow. Refused if other versions than previewed would become
    /// unreadable. No object is deleted, and no version is given up: the
    /// account can return ([`Self::account_returned`]).
    pub async fn declare_lost(
        &self,
        account: AccountId,
        token: PreviewToken,
        actor: &Actor<'_>,
    ) -> Result<(), MirrorError> {
        let now = now_ms()?;
        self.change(actor, async |conn: &mut SqliteConnection| {
            let from = [Lifecycle::Active, Lifecycle::Disabled, Lifecycle::Draining];
            require(conn, account, &from, "declared lost").await?;
            if self.plan_loss(conn, account).await?.token != token {
                return Err(MirrorError::PreviewChanged);
            }
            set_lifecycle(conn, account, Lifecycle::DeclaredLost).await?;
            sqlx::query(
                "INSERT INTO account_leaving (account_id, reason, since_ms) \
                 VALUES (?1, 'loss', ?2) ON CONFLICT (account_id) DO UPDATE SET \
                 reason = 'loss', paused = 0, since_ms = ?2",
            )
            .bind(account.get())
            .bind(now)
            .execute(&mut *conn)
            .await?;
            mark_lost(conn).await
        })
        .await?;
        self.pool.backends().close_lost(account).await;
        Ok(())
    }

    /// Takes a lost account back into use; the caller then opens it
    /// ([`BackendSet::activate`](crate::storage::pool::BackendSet::activate)).
    /// What is still recorded there counts again only once it was read and
    /// verified. What was replaced, deleted, or excluded meanwhile does not
    /// come back.
    pub async fn account_returned(
        &self,
        account: AccountId,
        actor: &Actor<'_>,
    ) -> Result<(), MirrorError> {
        self.change(actor, async |conn: &mut SqliteConnection| {
            require(conn, account, &[Lifecycle::DeclaredLost], "taken back").await?;
            // Never verified: the background verification reads them first.
            sqlx::query(
                "UPDATE shard_objects SET verified_at_ms = NULL \
                 WHERE account_id = ? AND damage = 'lost'",
            )
            .bind(account.get())
            .execute(&mut *conn)
            .await?;
            stay(conn, account).await
        })
        .await
    }

    /// How far a drain or a declared loss is; `None` for other accounts.
    pub async fn leaving(&self, account: AccountId) -> Result<Option<Leaving>, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let row: Option<(bool, bool, i64)> = sqlx::query_as(
                    "SELECT reason = 'loss', paused, since_ms FROM account_leaving \
                     WHERE account_id = ?",
                )
                .bind(account.get())
                .fetch_optional(&mut *conn)
                .await?;
                let Some((lost, paused, since_ms)) = row else {
                    return Ok(None);
                };
                let room = self.pool.drain_room(conn, account).await?;
                Ok(Some(Leaving {
                    lost,
                    paused,
                    since_ms,
                    to_move: room.objects,
                    others: room.others,
                }))
            },
        )
        .await
    }

    /// One owner action on an account, behind `actor`'s fence.
    async fn change(
        &self,
        actor: &Actor<'_>,
        act: impl AsyncFnOnce(&mut SqliteConnection) -> Result<(), MirrorError>,
    ) -> Result<(), MirrorError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                act(conn).await
            },
        )
        .await?;
        self.nudge();
        Ok(())
    }

    /// Queues a move for every version of a live file with shards on a
    /// leaving account of a host it targets, in bounded batches. Not after
    /// the owner cancelled one since the leaving began or was resumed.
    pub(super) async fn queue_moves(&self, now_ms: i64) -> Result<u64, MirrorError> {
        let (lost, moves) = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let lost: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM account_leaving WHERE reason = 'loss')",
                )
                .fetch_one(&mut *conn)
                .await?;
                Ok::<_, MirrorError>((lost, moves_to_queue(conn).await?))
            },
        )
        .await?;
        if lost {
            in_transaction(
                &self.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| mark_lost(conn).await,
            )
            .await?;
        }
        let mut queued = 0;
        for batch in moves.chunks(SCAN_BATCH as usize) {
            queued += in_transaction(
                &self.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| queue_move_batch(conn, batch, now_ms).await,
            )
            .await?;
        }
        Ok(queued)
    }
}

/// Versions with shards on a leaving account that have no job yet, and that
/// host, where the file still wants it.
async fn moves_to_queue(conn: &mut SqliteConnection) -> Result<Vec<(i64, i64)>, MirrorError> {
    let found: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT DISTINCT s.version_id, s.host_id, v.node_id \
         FROM account_leaving l CROSS JOIN shard_objects s ON s.account_id = l.account_id \
         JOIN file_versions v ON v.id = s.version_id JOIN nodes n ON n.id = v.node_id \
         WHERE l.paused = 0 AND s.state = 'stored' AND s.retiring = 0 \
           AND v.state = 'committed' AND n.deleted_at_ms IS NULL \
           AND NOT EXISTS (SELECT 1 FROM mirror_jobs j \
               WHERE j.version_id = s.version_id AND j.host_id = s.host_id \
                 AND (j.state IN ('queued', 'running', 'blocked') \
                   OR (j.kind = 'move' AND j.state = 'cancelled' \
                     AND j.updated_at_ms > l.since_ms))) \
         ORDER BY s.version_id, s.host_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let targets = namespace::Targets::default()
        .of(conn, found.iter().map(|f| f.2))
        .await?;
    Ok(found
        .into_iter()
        .filter(|(_, host, node)| {
            targets
                .get(node)
                .is_some_and(|t| t.contains(&HostId::new(*host)))
        })
        .map(|(version, host, _)| (version, host))
        .collect())
}

/// Queues `moves`, unless the drain was paused or the owner cancelled one
/// since they were read. What else changed stops the job when it runs.
async fn queue_move_batch(
    conn: &mut SqliteConnection,
    moves: &[(i64, i64)],
    now_ms: i64,
) -> Result<u64, MirrorError> {
    let mut queued = 0;
    for (version, host) in moves {
        queued += sqlx::query(
            "INSERT OR IGNORE INTO mirror_jobs (version_id, host_id, kind, state, generation, \
             created_at_ms, updated_at_ms) \
             SELECT ?1, ?2, 'move', 'queued', generation, ?3, ?3 FROM mirror_settings \
             WHERE EXISTS (SELECT 1 FROM account_leaving l JOIN accounts a ON a.id = l.account_id \
                 WHERE a.host_id = ?2 AND l.paused = 0 AND NOT EXISTS ( \
                     SELECT 1 FROM mirror_jobs j WHERE j.version_id = ?1 AND j.host_id = ?2 \
                       AND j.kind = 'move' AND j.state = 'cancelled' \
                       AND j.updated_at_ms > l.since_ms))",
        )
        .bind(version)
        .bind(host)
        .bind(now_ms)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    Ok(queued)
}

/// Nothing on a lost account counts, whatever was stored there since: a
/// write that was running when the loss was declared may add to it.
async fn mark_lost(conn: &mut SqliteConnection) -> Result<(), MirrorError> {
    for sql in [
        "UPDATE shard_objects SET damage = 'lost' WHERE account_id IN \
           (SELECT account_id FROM account_leaving WHERE reason = 'loss') \
         AND state = 'stored' AND retiring = 0 AND damage IS NOT 'lost'",
        // Uploads of unknown outcome: not to be waited for.
        "UPDATE shard_objects SET retiring = 1 WHERE account_id IN \
           (SELECT account_id FROM account_leaving WHERE reason = 'loss') \
         AND state = 'planned' AND retiring = 0 \
         AND (SELECT state FROM file_versions WHERE id = version_id) <> 'staged'",
    ] {
        sqlx::query(sql).execute(&mut *conn).await?;
    }
    Ok(())
}

async fn lifecycle(
    conn: &mut SqliteConnection,
    account: AccountId,
) -> Result<Lifecycle, MirrorError> {
    let raw: Option<String> = sqlx::query_scalar("SELECT lifecycle FROM accounts WHERE id = ?")
        .bind(account.get())
        .fetch_optional(&mut *conn)
        .await?;
    let raw = raw.ok_or(MirrorError::AccountNotFound(account))?;
    Lifecycle::parse(&raw).ok_or_else(|| MirrorError::Corrupt(format!("lifecycle {raw:?}")))
}

async fn require(
    conn: &mut SqliteConnection,
    account: AccountId,
    from: &[Lifecycle],
    action: &'static str,
) -> Result<(), MirrorError> {
    let state = lifecycle(conn, account).await?;
    if from.contains(&state) {
        Ok(())
    } else {
        Err(MirrorError::WrongLifecycle {
            account,
            state,
            action,
        })
    }
}

async fn set_lifecycle(
    conn: &mut SqliteConnection,
    account: AccountId,
    to: Lifecycle,
) -> Result<(), MirrorError> {
    sqlx::query("UPDATE accounts SET lifecycle = ? WHERE id = ?")
        .bind(to.as_str())
        .bind(account.get())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn stay(conn: &mut SqliteConnection, account: AccountId) -> Result<(), MirrorError> {
    set_lifecycle(conn, account, Lifecycle::Active).await?;
    sqlx::query("DELETE FROM account_leaving WHERE account_id = ?")
        .bind(account.get())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn holds_backups(
    conn: &mut SqliteConnection,
    account: AccountId,
) -> Result<bool, MirrorError> {
    let n: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM backup_accounts WHERE account_id = ?1) \
         + (SELECT COUNT(*) FROM checkpoint_copies WHERE account_id = ?1 AND state <> 'absent')",
    )
    .bind(account.get())
    .fetch_one(&mut *conn)
    .await?;
    Ok(count(n)? > 0)
}
