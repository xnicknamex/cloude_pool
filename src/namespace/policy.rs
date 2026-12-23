//! Mirror policy (M5-1, ADR 0013). Each directory or file can name, per
//! host, an explicit include or exclude; no choice means it inherits its
//! parent's. The root's includes are the pool's default targets. A node's
//! effective targets are found by applying the choices from the root down
//! to it, so a new child follows its parent, and a moved node keeps its own
//! choices and inherits the rest from its new parent.
//!
//! Policies name hosts, never plugins: a host whose accounts lack their
//! plugin stays a target. Desired targets are separate from the copies a
//! version actually has. Every change raises the policy generation, so
//! work planned under an older policy can tell that it is stale.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use sqlx::SqliteConnection;

use super::locks::Actor;
use super::{Namespace, NamespaceError, NamespacePath, NodeId, resolve};
use crate::hosts::HostId;
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, id_list, in_transaction};

/// An explicit per-host choice on one node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirrorChoice {
    /// This node targets the host, whatever its ancestors say.
    Include,
    /// This node does not target the host, whatever its ancestors say.
    Exclude,
}

impl MirrorChoice {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Include => "include",
            Self::Exclude => "exclude",
        }
    }

    fn parse(raw: &str) -> Result<Self, NamespaceError> {
        match raw {
            "include" => Ok(Self::Include),
            "exclude" => Ok(Self::Exclude),
            _ => Err(NamespaceError::Corrupt(format!("mirror choice {raw:?}"))),
        }
    }
}

/// The effective targets of node `id`: its ancestors' choices applied from
/// the root down, then its own.
pub(crate) async fn effective_targets(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<BTreeSet<HostId>, NamespaceError> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "WITH RECURSIVE up (id, parent_id, depth) AS ( \
             SELECT id, parent_id, 0 FROM nodes WHERE id = ? \
             UNION ALL \
             SELECT n.id, n.parent_id, up.depth + 1 FROM nodes n JOIN up ON n.id = up.parent_id \
         ) \
         SELECT c.host_id, c.choice FROM up JOIN mirror_choices c ON c.node_id = up.id \
         ORDER BY up.depth DESC",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let mut targets = BTreeSet::new();
    for (host, choice) in rows {
        match MirrorChoice::parse(&choice)? {
            MirrorChoice::Include => targets.insert(HostId::new(host)),
            MirrorChoice::Exclude => targets.remove(&HostId::new(host)),
        };
    }
    Ok(targets)
}

/// The effective targets of many nodes. Those of a folder are looked up once
/// for everything in it, so one value must not outlive the transaction whose
/// answer has to be exact.
#[derive(Default)]
pub(crate) struct Targets {
    folders: HashMap<i64, Arc<BTreeSet<HostId>>>,
}

impl Targets {
    pub(crate) async fn of(
        &mut self,
        conn: &mut SqliteConnection,
        nodes: impl IntoIterator<Item = i64>,
    ) -> Result<HashMap<i64, Arc<BTreeSet<HostId>>>, NamespaceError> {
        let asked = parents_of(conn, nodes).await?;
        // Upwards, a level at a time, until every folder is known.
        let mut levels = Vec::new();
        let mut unknown = self.unknown_parents(&asked);
        while !unknown.is_empty() {
            let level = parents_of(conn, unknown).await?;
            unknown = self.unknown_parents(&level);
            levels.push(level);
        }
        for level in levels.into_iter().rev() {
            for row in level {
                let targets = self.resolve(conn, row).await?;
                self.folders.insert(row.0, targets);
            }
        }
        let mut out = HashMap::with_capacity(asked.len());
        for row in asked {
            out.insert(row.0, self.resolve(conn, row).await?);
        }
        Ok(out)
    }

    fn unknown_parents(&self, rows: &[(i64, Option<i64>, bool)]) -> BTreeSet<i64> {
        rows.iter()
            .filter(|(_, _, own)| !own)
            .filter_map(|&(_, parent, _)| parent)
            .filter(|parent| !self.folders.contains_key(parent))
            .collect()
    }

    /// A node without a choice of its own has its folder's targets.
    async fn resolve(
        &self,
        conn: &mut SqliteConnection,
        (node, parent, own): (i64, Option<i64>, bool),
    ) -> Result<Arc<BTreeSet<HostId>>, NamespaceError> {
        let known = parent.filter(|_| !own).and_then(|p| self.folders.get(&p));
        Ok(match known {
            Some(targets) => Arc::clone(targets),
            None => Arc::new(effective_targets(conn, node).await?),
        })
    }
}

/// Each node with its parent, and whether it has a choice of its own.
async fn parents_of(
    conn: &mut SqliteConnection,
    nodes: impl IntoIterator<Item = i64>,
) -> Result<Vec<(i64, Option<i64>, bool)>, NamespaceError> {
    Ok(sqlx::query_as(
        "SELECT n.id, n.parent_id, \
                EXISTS (SELECT 1 FROM mirror_choices c WHERE c.node_id = n.id) \
         FROM json_each(?) j CROSS JOIN nodes n ON n.id = j.value",
    )
    .bind(id_list(nodes))
    .fetch_all(&mut *conn)
    .await?)
}

/// Raises the policy generation and returns the new one.
pub(crate) async fn next_generation(conn: &mut SqliteConnection) -> Result<u64, NamespaceError> {
    let generation: i64 = sqlx::query_scalar(
        "UPDATE mirror_settings SET generation = generation + 1 WHERE singleton = 1 \
         RETURNING generation",
    )
    .fetch_one(&mut *conn)
    .await?;
    u64::try_from(generation)
        .map_err(|_| NamespaceError::Corrupt(format!("policy generation {generation}")))
}

/// The current policy generation.
pub(crate) async fn policy_generation(conn: &mut SqliteConnection) -> Result<u64, NamespaceError> {
    let generation: i64 =
        sqlx::query_scalar("SELECT generation FROM mirror_settings WHERE singleton = 1")
            .fetch_one(&mut *conn)
            .await?;
    u64::try_from(generation)
        .map_err(|_| NamespaceError::Corrupt(format!("policy generation {generation}")))
}

/// The id of the entry at `path`.
pub(crate) async fn node_id_in(
    conn: &mut SqliteConnection,
    path: &NamespacePath,
) -> Result<NodeId, NamespaceError> {
    Ok(NodeId(resolve(conn, path).await?.id))
}

pub(crate) async fn require_host(
    conn: &mut SqliteConnection,
    host: HostId,
) -> Result<(), NamespaceError> {
    let known: Option<i64> = sqlx::query_scalar("SELECT id FROM hosts WHERE id = ?")
        .bind(host.get())
        .fetch_optional(&mut *conn)
        .await?;
    match known {
        Some(_) => Ok(()),
        None => Err(NamespaceError::HostNotFound(host)),
    }
}

/// What node `id` inherits: its parent's effective targets, none at the
/// root.
pub(crate) async fn inherited_targets(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<BTreeSet<HostId>, NamespaceError> {
    match parent_of(conn, id).await? {
        Some(parent) => effective_targets(conn, parent).await,
        None => Ok(BTreeSet::new()),
    }
}

async fn parent_of(conn: &mut SqliteConnection, id: i64) -> Result<Option<i64>, NamespaceError> {
    Ok(
        sqlx::query_scalar("SELECT parent_id FROM nodes WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// Sets the own choice of node `id` for `host`, or with `None` removes it.
/// At the root, where nothing is inherited, an exclude is no choice.
/// Returns the new policy generation.
pub(crate) async fn set_choice(
    conn: &mut SqliteConnection,
    id: i64,
    host: HostId,
    choice: Option<MirrorChoice>,
) -> Result<u64, NamespaceError> {
    let choice = match choice {
        Some(MirrorChoice::Exclude) if parent_of(conn, id).await?.is_none() => None,
        other => other,
    };
    put_choice(conn, id, host, choice).await?;
    next_generation(conn).await
}

/// Removes the own choices for `host` of every live node below `id`.
pub(crate) async fn clear_choices_below(
    conn: &mut SqliteConnection,
    id: i64,
    host: HostId,
) -> Result<(), NamespaceError> {
    sqlx::query(
        "DELETE FROM mirror_choices WHERE host_id = ?2 AND node_id IN ( \
             WITH RECURSIVE sub (id) AS ( \
                 SELECT id FROM nodes WHERE parent_id = ?1 AND deleted_at_ms IS NULL \
                 UNION ALL \
                 SELECT n.id FROM sub JOIN nodes n ON n.parent_id = sub.id \
                 WHERE n.deleted_at_ms IS NULL \
             ) SELECT id FROM sub)",
    )
    .bind(id)
    .bind(host.get())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn put_choice(
    conn: &mut SqliteConnection,
    id: i64,
    host: HostId,
    choice: Option<MirrorChoice>,
) -> Result<(), NamespaceError> {
    match choice {
        Some(choice) => {
            sqlx::query(
                "INSERT INTO mirror_choices (node_id, host_id, choice) VALUES (?, ?, ?) \
                 ON CONFLICT (node_id, host_id) DO UPDATE SET choice = excluded.choice",
            )
            .bind(id)
            .bind(host.get())
            .bind(choice.as_str())
            .execute(&mut *conn)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM mirror_choices WHERE node_id = ? AND host_id = ?")
                .bind(id)
                .bind(host.get())
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

impl Namespace {
    /// The explicit choices on `path` itself, by host.
    pub async fn mirror_choices(
        &self,
        path: &NamespacePath,
    ) -> Result<BTreeMap<HostId, MirrorChoice>, NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let node = resolve(conn, path).await?;
                let rows: Vec<(i64, String)> =
                    sqlx::query_as("SELECT host_id, choice FROM mirror_choices WHERE node_id = ?")
                        .bind(node.id)
                        .fetch_all(&mut *conn)
                        .await?;
                rows.into_iter()
                    .map(|(host, choice)| Ok((HostId::new(host), MirrorChoice::parse(&choice)?)))
                    .collect()
            },
        )
        .await
    }

    /// Sets the choice for `host` on `path`, or with `None` removes it, so
    /// the node inherits again. Nothing is previewed and no copy is removed:
    /// the owner's changes go through `Mirrors::confirm`. At the root, where nothing is inherited,
    /// an exclude is the same as no choice. Returns the new policy
    /// generation.
    pub async fn set_mirror_choice(
        &self,
        path: &NamespacePath,
        host: HostId,
        choice: Option<MirrorChoice>,
        actor: &Actor<'_>,
    ) -> Result<u64, NamespaceError> {
        in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                actor.check_fence(conn).await?;
                let node = resolve(conn, path).await?;
                require_host(conn, host).await?;
                set_choice(conn, node.id, host, choice).await
            },
        )
        .await
    }

    /// The effective targets of the entry at `path`.
    pub async fn mirror_targets(
        &self,
        path: &NamespacePath,
    ) -> Result<BTreeSet<HostId>, NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let node = resolve(conn, path).await?;
                effective_targets(conn, node.id).await
            },
        )
        .await
    }

    /// The effective targets of node `id`, live or not.
    pub async fn mirror_targets_of(&self, id: NodeId) -> Result<BTreeSet<HostId>, NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| effective_targets(conn, id.get()).await,
        )
        .await
    }

    /// Where a new version written at `path` goes: the entry's own targets,
    /// or for a new name its parent directory's, which it will inherit.
    /// Refused when there is none: a write is never accepted with nowhere
    /// to go.
    pub async fn write_targets(
        &self,
        path: &NamespacePath,
    ) -> Result<BTreeSet<HostId>, NamespaceError> {
        let targets = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let node = match resolve(conn, path).await {
                    Ok(node) => node,
                    Err(NamespaceError::NotFound(_)) => {
                        let parent = path
                            .split_last()
                            .map_or_else(NamespacePath::root, |(parent, _)| parent);
                        resolve(conn, &parent).await?
                    }
                    Err(e) => return Err(e),
                };
                effective_targets(conn, node.id).await
            },
        )
        .await?;
        if targets.is_empty() {
            return Err(NamespaceError::NoMirrorTarget(path.clone()));
        }
        Ok(targets)
    }

    /// The current policy generation.
    pub async fn mirror_generation(&self) -> Result<u64, NamespaceError> {
        in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| policy_generation(conn).await,
        )
        .await
    }
}
