//! Owner actions on mirrors (M5-3, M5-4, ADR 0013 sections 4 and 5): change
//! a file's or directory's policy for one host, which starts mirroring to it
//! or removes its copies, and repair a host's copies.
//!
//! A policy change is previewed. A preview's token names the entry
//! by id, the policy generation, and for a removal every version whose copy
//! would be deleted; [`Mirrors::confirm`] computes it again in the write
//! transaction that changes the policy, and refuses if it differs. A
//! confirmed removal queues its jobs in that transaction. Starting needs no
//! jobs of its own: the reconciler derives them from the policy.
//!
//! A version that is committed to an excluded host later (its write had
//! chosen its hosts before) or a file moved in with a copy there is not
//! part of the confirmed removal: that copy stays until the owner removes
//! the host again.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use super::{JobKind, MirrorError, Mirrors, count, now_ms, set_state};
use crate::audit;
use crate::hosts::HostId;
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace::{
    self, Actor, FileVersionId, MirrorChoice, NamespaceError, NamespacePath, NodeId,
};
use crate::storage::pool::min_complete_mirrors;

/// Unsafe versions a preview lists by id; it counts all of them.
pub const PREVIEW_UNSAFE: usize = 100;

/// A policy change for one host on one entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MirrorChange {
    /// The entry's own choice from now on; `None` inherits its parent's.
    pub choice: Option<MirrorChoice>,
    /// Also remove the own choices for the host of everything now below the
    /// entry, so that all of it follows. Otherwise they stay.
    pub replace_below: bool,
}

/// Names one preview; see the module documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewToken(pub [u8; 32]);

impl PreviewToken {
    pub fn to_hex(self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The token [`Self::to_hex`] wrote; `None` for anything else.
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text.as_bytes();
        if digits.len() != 64 {
            return None;
        }
        let mut out = [0; 32];
        for (byte, pair) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
            let value = |d: u8| {
                char::from(d)
                    .to_digit(16)
                    .and_then(|v| u8::try_from(v).ok())
            };
            *byte = value(pair[0])? << 4 | value(pair[1])?;
        }
        Some(Self(out))
    }
}

/// What a change would do now. Nothing has changed yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirrorPreview {
    pub change: MirrorChange,
    /// Whether the entry targets the host afterwards: then the host gains
    /// what it lacks, otherwise its copies are deleted.
    pub targeted: bool,
    pub node: NodeId,
    pub host: HostId,
    /// Policy generation it was computed at.
    pub generation: u64,
    /// Files with versions that gain or lose shards, and those versions,
    /// current and older retained ones.
    pub files: u64,
    pub versions: u64,
    /// Objects to upload or delete, and their bytes.
    pub objects: u64,
    pub object_bytes: u64,
    /// Entries below with their own opposite choice for the host, which
    /// stay and are not affected; with `replace_below`, all entries below
    /// whose own choice is removed.
    pub exceptions: u64,
    /// The entry's targets now and afterwards.
    pub targets_now: BTreeSet<HostId>,
    pub targets: BTreeSet<HostId>,
    /// Starting: distinct accounts the largest profile needs, accounts of
    /// the host that can take data now, and their free bytes. A host that
    /// falls short becomes a target whose jobs are blocked.
    pub accounts_needed: u8,
    pub accounts_usable: usize,
    pub free_bytes: u64,
    /// Removing: complete mirrors that must survive, how many versions
    /// would keep fewer, and the first of them with what they would keep.
    /// The action is refused unless this is 0.
    pub min_complete_mirrors: usize,
    pub unsafe_versions: u64,
    pub first_unsafe: Vec<(FileVersionId, usize)>,
    pub token: PreviewToken,
}

/// What a repair would check; see [`Mirrors::repair`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepairPreview {
    pub versions: u64,
    /// Objects recorded on the host, all of which are downloaded, and
    /// their bytes.
    pub objects: u64,
    pub object_bytes: u64,
    /// Objects the host lacks on record, and their bytes: uploaded.
    pub missing_objects: u64,
    pub missing_bytes: u64,
}

/// A confirmed action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accepted {
    /// The policy generation it created.
    pub generation: u64,
    /// Removal jobs queued. The copies exist until these are done.
    pub jobs: u64,
}

struct Plan {
    preview: MirrorPreview,
    affected: Vec<FileVersionId>,
}

impl Mirrors {
    /// What `change` for `host` on the entry at `path` would do.
    pub async fn preview(
        &self,
        path: &NamespacePath,
        host: HostId,
        change: MirrorChange,
    ) -> Result<MirrorPreview, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                Ok(self.plan(conn, path, host, change).await?.preview)
            },
        )
        .await
    }

    /// Carries out a previewed change for `actor`, whose fence is checked
    /// first. Refused if the preview no longer holds, or if a removal would
    /// leave a version too few complete mirrors; then nothing changes.
    pub async fn confirm(
        &self,
        path: &NamespacePath,
        host: HostId,
        change: MirrorChange,
        token: PreviewToken,
        actor: &Actor<'_>,
    ) -> Result<Accepted, MirrorError> {
        let now = now_ms()?;
        let accepted = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let Plan { preview, affected } = self.plan(conn, path, host, change).await?;
                if preview.token != token {
                    return Err(MirrorError::PreviewChanged);
                }
                if !preview.targeted {
                    if preview.unsafe_versions > 0 {
                        return Err(MirrorError::TooFewMirrors {
                            versions: preview.unsafe_versions,
                            floor: preview.min_complete_mirrors,
                        });
                    }
                    if preview.targets.is_empty() {
                        return Err(NamespaceError::NoMirrorTarget(path.clone()).into());
                    }
                }
                let node = preview.node.get();
                if change.replace_below {
                    namespace::clear_choices_below(conn, node, host).await?;
                }
                let generation = namespace::set_choice(conn, node, host, change.choice).await?;
                let mut jobs = 0;
                if !preview.targeted {
                    for &version in &affected {
                        queue_removal(conn, version, host, generation, now).await?;
                        jobs += 1;
                    }
                }
                let choice = change.choice.map_or("inherit", MirrorChoice::as_str);
                let action = if jobs > 0 {
                    "mirror removal confirmed"
                } else {
                    "mirror policy changed"
                };
                let host = host_label(conn, host).await?;
                let below = if change.replace_below {
                    ", replacing the choices below"
                } else {
                    ""
                };
                let subject = format!("{path} on {host}: {choice}{below}");
                audit::record(conn, action, &subject).await?;
                Ok(Accepted { generation, jobs })
            },
        )
        .await?;
        self.nudge();
        Ok(accepted)
    }

    /// What [`Self::repair`] of `path` on `host` would check now.
    pub async fn repair_preview(
        &self,
        path: &NamespacePath,
        host: HostId,
    ) -> Result<RepairPreview, MirrorError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let mut preview = RepairPreview::default();
                for version in repairable(conn, path, host).await? {
                    let (objects, bytes, _) = held_on(conn, version, host).await?;
                    let (missing, missing_bytes, _) = missing_on(conn, version, host).await?;
                    preview.versions += 1;
                    preview.objects += objects;
                    preview.object_bytes += bytes;
                    preview.missing_objects += missing;
                    preview.missing_bytes += missing_bytes;
                }
                Ok(preview)
            },
        )
        .await
    }

    /// Queues a repair of every version at or below `path` that targets
    /// `host`: each recorded shard is checked, and only missing or invalid
    /// ones are replaced. A job already running for a version is left to
    /// finish. Returns how many repairs are queued.
    pub async fn repair(
        &self,
        path: &NamespacePath,
        host: HostId,
        actor: &Actor<'_>,
    ) -> Result<u64, MirrorError> {
        let now = now_ms()?;
        let queued = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let versions = repairable(conn, path, host).await?;
                let generation = namespace::policy_generation(conn).await?;
                let mut queued = 0;
                for version in versions {
                    queued += queue_repair(conn, version, host, generation, now).await?;
                }
                let host = host_label(conn, host).await?;
                let subject = format!("{path} on {host}: {queued} versions");
                audit::record(conn, "repair confirmed", &subject).await?;
                Ok::<_, MirrorError>(queued)
            },
        )
        .await?;
        self.nudge();
        Ok(queued)
    }

    // shortcut: walks the whole subtree with a few queries per version, for
    // a confirmation inside the write transaction. Split it into a durable,
    // resumable operation if confirming on large trees blocks writes too
    // long.
    async fn plan(
        &self,
        conn: &mut SqliteConnection,
        path: &NamespacePath,
        host: HostId,
        change: MirrorChange,
    ) -> Result<Plan, MirrorError> {
        let node = namespace::node_id_in(conn, path).await?;
        namespace::require_host(conn, host).await?;
        let generation = namespace::policy_generation(conn).await?;
        let targeted = match change.choice {
            Some(choice) => choice == MirrorChoice::Include,
            None => namespace::inherited_targets(conn, node.get())
                .await?
                .contains(&host),
        };
        let targets_now = namespace::effective_targets(conn, node.get()).await?;
        let mut targets = targets_now.clone();
        if targeted {
            targets.insert(host);
        } else {
            targets.remove(&host);
        }
        let mut preview = MirrorPreview {
            change,
            targeted,
            node,
            host,
            generation,
            files: 0,
            versions: 0,
            objects: 0,
            object_bytes: 0,
            exceptions: exceptions_below(conn, node, host, targeted, change.replace_below).await?,
            targets_now,
            targets,
            accounts_needed: 0,
            accounts_usable: 0,
            free_bytes: 0,
            min_complete_mirrors: min_complete_mirrors(conn).await?,
            unsafe_versions: 0,
            first_unsafe: Vec::new(),
            token: PreviewToken([0; 32]),
        };
        let mut affected = Vec::new();
        let mut files = BTreeSet::new();
        let scope = Scope {
            node,
            start: targeted,
            keep_choices: !change.replace_below,
        };
        for (version, file) in versions_below(conn, scope, host, targeted).await? {
            let (objects, bytes, shards) = if targeted {
                missing_on(conn, version, host).await?
            } else {
                held_on(conn, version, host).await?
            };
            if objects == 0 {
                continue;
            }
            files.insert(file);
            preview.versions += 1;
            preview.objects += objects;
            preview.object_bytes += bytes;
            preview.accounts_needed = preview.accounts_needed.max(shards);
            if !targeted {
                let keeps = self.pool.survivors(conn, version, host).await?.len();
                if keeps < preview.min_complete_mirrors {
                    preview.unsafe_versions += 1;
                    if preview.first_unsafe.len() < PREVIEW_UNSAFE {
                        preview.first_unsafe.push((version, keeps));
                    }
                }
            }
            affected.push(version);
        }
        preview.files = files.len() as u64;
        if targeted {
            let room = self.pool.host_room(conn, host).await?;
            preview.accounts_usable = room.accounts;
            preview.free_bytes = room.bytes;
        }
        preview.token = token(&preview, &affected);
        Ok(Plan { preview, affected })
    }
}

fn token(preview: &MirrorPreview, affected: &[FileVersionId]) -> PreviewToken {
    let mut hash = Sha256::new();
    hash.update([
        match preview.change.choice {
            None => 0,
            Some(MirrorChoice::Include) => 1,
            Some(MirrorChoice::Exclude) => 2,
        },
        u8::from(preview.change.replace_below),
        u8::from(preview.targeted),
    ]);
    hash.update(preview.node.get().to_le_bytes());
    hash.update(preview.host.get().to_le_bytes());
    hash.update(preview.generation.to_le_bytes());
    // Starting destroys nothing, and its versions shrink as jobs finish.
    if !preview.targeted {
        for version in affected {
            hash.update(version.get().to_le_bytes());
        }
    }
    PreviewToken(hash.finalize().into())
}

/// The versions at or below `path` that target `host` now.
async fn repairable(
    conn: &mut SqliteConnection,
    path: &NamespacePath,
    host: HostId,
) -> Result<Vec<FileVersionId>, MirrorError> {
    let node = namespace::node_id_in(conn, path).await?;
    namespace::require_host(conn, host).await?;
    let start = namespace::effective_targets(conn, node.get())
        .await?
        .contains(&host);
    let scope = Scope {
        node,
        start,
        keep_choices: true,
    };
    let versions = versions_below(conn, scope, host, true).await?;
    Ok(versions.into_iter().map(|(version, _)| version).collect())
}

/// A subtree under an assumed policy: `node` itself targets the host
/// (`start`) or not, and the own choices below it count or not.
#[derive(Clone, Copy)]
struct Scope {
    node: NodeId,
    start: bool,
    keep_choices: bool,
}

/// Committed versions with content, each with its file, of the live files
/// in `scope` that would (`targeted`) or would not target `host`.
async fn versions_below(
    conn: &mut SqliteConnection,
    scope: Scope,
    host: HostId,
    targeted: bool,
) -> Result<Vec<(FileVersionId, i64)>, MirrorError> {
    let ids: Vec<(i64, i64)> = sqlx::query_as(
        "WITH RECURSIVE sub (id, targeted) AS ( \
             SELECT ?1, ?2 \
             UNION ALL \
             SELECT n.id, CASE c.choice WHEN 'include' THEN 1 WHEN 'exclude' THEN 0 \
                          ELSE sub.targeted END \
             FROM sub JOIN nodes n ON n.parent_id = sub.id \
             LEFT JOIN mirror_choices c ON c.node_id = n.id AND c.host_id = ?3 AND ?5 \
             WHERE n.deleted_at_ms IS NULL \
         ) \
         SELECT v.id, v.node_id FROM sub JOIN file_versions v ON v.node_id = sub.id \
         JOIN version_content c ON c.version_id = v.id \
         WHERE sub.targeted = ?4 AND v.state = 'committed' ORDER BY v.id",
    )
    .bind(scope.node.get())
    .bind(scope.start)
    .bind(host.get())
    .bind(targeted)
    .bind(scope.keep_choices)
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids
        .into_iter()
        .map(|(id, node)| (FileVersionId::new(id), node))
        .collect())
}

/// Entries below `node` with their own choice for `host`: `all` of them, or
/// those against `targeted`.
async fn exceptions_below(
    conn: &mut SqliteConnection,
    node: NodeId,
    host: HostId,
    targeted: bool,
    all: bool,
) -> Result<u64, MirrorError> {
    let n: i64 = sqlx::query_scalar(
        "WITH RECURSIVE sub (id) AS ( \
             SELECT id FROM nodes WHERE parent_id = ?1 AND deleted_at_ms IS NULL \
             UNION ALL \
             SELECT n.id FROM sub JOIN nodes n ON n.parent_id = sub.id \
             WHERE n.deleted_at_ms IS NULL \
         ) \
         SELECT COUNT(*) FROM sub JOIN mirror_choices c ON c.node_id = sub.id \
         WHERE c.host_id = ?2 AND (?4 OR c.choice = ?3)",
    )
    .bind(node.get())
    .bind(host.get())
    .bind(if targeted { "exclude" } else { "include" })
    .bind(all)
    .fetch_one(&mut *conn)
    .await?;
    count(n)
}

/// Objects and bytes `host` lacks of `version`, and the profile's k+m.
async fn missing_on(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
) -> Result<(u64, u64, u8), MirrorError> {
    // Every host's object of a slot is identical, so any row has its size.
    let (objects, bytes, shards): (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(len), 0), \
           (SELECT data_shards + parity_shards FROM version_content WHERE version_id = ?1) \
         FROM (SELECT MAX(object_len) AS len FROM shard_objects WHERE version_id = ?1 \
               GROUP BY stripe, shard_index \
               HAVING SUM(host_id = ?2 AND state = 'stored' AND retiring = 0) = 0)",
    )
    .bind(version.get())
    .bind(host.get())
    .fetch_one(&mut *conn)
    .await?;
    Ok((count(objects)?, count(bytes)?, small(shards)?))
}

/// Objects and bytes of `version` that may exist on `host`.
async fn held_on(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
) -> Result<(u64, u64, u8), MirrorError> {
    let (objects, bytes): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(object_len), 0) FROM shard_objects \
         WHERE version_id = ? AND host_id = ? AND state <> 'absent'",
    )
    .bind(version.get())
    .bind(host.get())
    .fetch_one(&mut *conn)
    .await?;
    Ok((count(objects)?, count(bytes)?, 0))
}

fn small(n: i64) -> Result<u8, MirrorError> {
    u8::try_from(n).map_err(|_| MirrorError::Corrupt(format!("shard count {n}")))
}

/// The open job of `version` and `host`, if any.
async fn open_job(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
) -> Result<Option<(i64, JobKind, bool)>, MirrorError> {
    let row: Option<(i64, String, bool)> = sqlx::query_as(
        "SELECT id, kind, state = 'running' FROM mirror_jobs WHERE version_id = ? \
         AND host_id = ? AND state IN ('queued', 'running', 'blocked')",
    )
    .bind(version.get())
    .bind(host.get())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|(id, kind, running)| Ok((id, JobKind::parse(&kind)?, running)))
        .transpose()
}

/// Replaces the pair's open job by a removal. A copy that is running loses
/// its claim and deletes its upload; the removal runs in a later step, when
/// that run has ended.
async fn queue_removal(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    generation: u64,
    now_ms: i64,
) -> Result<(), MirrorError> {
    if let Some((id, _, _)) = open_job(conn, version, host).await? {
        let reason = "replaced by the removal of the host";
        set_state(conn, id, super::JobState::Cancelled, reason, None, now_ms).await?;
    }
    insert_job(conn, version, host, JobKind::Remove, generation, now_ms).await
}

/// Queues a repair unless a job of the pair is running; returns 1 if it did.
async fn queue_repair(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    generation: u64,
    now_ms: i64,
) -> Result<u64, MirrorError> {
    if let Some((id, kind, running)) = open_job(conn, version, host).await? {
        if running {
            return Ok(0);
        }
        if kind == JobKind::Remove {
            let reason = "the host is a target of the file again";
            set_state(conn, id, super::JobState::Cancelled, reason, None, now_ms).await?;
        } else {
            sqlx::query(
                "UPDATE mirror_jobs SET kind = 'repair', state = 'queued', \
                 detail = 'repair requested by the owner', retry_at_ms = NULL, \
                 generation = ?, updated_at_ms = ? WHERE id = ?",
            )
            .bind(generation_sql(generation)?)
            .bind(now_ms)
            .bind(id)
            .execute(&mut *conn)
            .await?;
            return Ok(1);
        }
    }
    insert_job(conn, version, host, JobKind::Repair, generation, now_ms).await?;
    Ok(1)
}

async fn insert_job(
    conn: &mut SqliteConnection,
    version: FileVersionId,
    host: HostId,
    kind: JobKind,
    generation: u64,
    now_ms: i64,
) -> Result<(), MirrorError> {
    sqlx::query(
        "INSERT INTO mirror_jobs (version_id, host_id, kind, state, generation, \
         created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?5)",
    )
    .bind(version.get())
    .bind(host.get())
    .bind(kind.as_str())
    .bind(generation_sql(generation)?)
    .bind(now_ms)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn generation_sql(generation: u64) -> Result<i64, MirrorError> {
    i64::try_from(generation)
        .map_err(|_| MirrorError::Corrupt(format!("policy generation {generation}")))
}

async fn host_label(conn: &mut SqliteConnection, host: HostId) -> Result<String, MirrorError> {
    Ok(sqlx::query_scalar("SELECT label FROM hosts WHERE id = ?")
        .bind(host.get())
        .fetch_one(conn)
        .await?)
}
