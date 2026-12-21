//! Server-side copy (M3-2, ADR 0011 section 2).
//!
//! A copy is a new logical node under the destination's placement, never a
//! shared version or shared shards (docs/namespace-and-mirrors.md section 7):
//! each source version is read back through the verified read path and
//! written again as a new staged version, with a new salt. Only then does
//! one write transaction replace the destination (if allowed) and publish
//! the whole copy, so a copy of a directory appears completely or not at
//! all. A failure abandons every version the copy staged.

use sqlx::SqliteConnection;

use super::{Pool, PoolError, StagedGuard, check_fence, commit_checked_in};
use crate::hosts::HostId;
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, in_transaction};
use crate::namespace::{
    self, Actor, CommitPrecondition, FileVersionId, MoveMode, NamespacePath, Node, NodePin,
};

/// Most nodes (files and directories, the root included) one copy handles.
/// The snapshot of the source is held in memory, and the publishing
/// transaction grows with it.
pub const MAX_COPY_NODES: usize = 10_000;
/// Plaintext buffered between a copy's read and its write.
const COPY_PIPE_BYTES: usize = 256 * 1024;

/// How much of a directory a copy takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyDepth {
    /// The node only; a directory is copied without its members.
    Zero,
    /// The node and everything below it.
    Infinity,
}

/// What a [`Pool::copy`] published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyOutcome {
    /// The new node at the destination.
    pub node: Node,
    /// Something existed at the destination and was replaced.
    pub replaced: bool,
    pub directories: u64,
    pub files: u64,
    /// Logical bytes written.
    pub bytes: u64,
}

impl Pool {
    /// Copies the node at `from` to `to` for `actor`, writing new versions
    /// on `hosts`.
    ///
    /// The source is snapshotted once (at most [`MAX_COPY_NODES`] nodes), so
    /// a file changed during the copy is copied as it was. The actor's fence
    /// and the destination are checked before any transfer and again when
    /// publishing: its parent
    /// must exist, a directory cannot be copied into its own subtree, an
    /// existing destination is replaced only as `mode` allows (and never if
    /// it contains the source), and the locks on the destination parent and
    /// a replaced subtree must be satisfied. Source locks do not matter: a
    /// copy does not change the source.
    pub async fn copy(
        &self,
        from: &NamespacePath,
        to: &NamespacePath,
        mode: MoveMode,
        depth: CopyDepth,
        hosts: &[HostId],
        actor: &Actor<'_>,
    ) -> Result<CopyOutcome, PoolError> {
        self.copy_checked(from, to, mode, depth, None, hosts, actor)
            .await
    }

    /// [`Pool::copy`] that also fails before any transfer unless the
    /// source is still the node `pin` names ([`NodePin`]). The check runs in
    /// the transaction that takes the snapshot, and the snapshot fixes the
    /// versions copied, so the copy is of exactly the pinned version even if
    /// the source changes while the copy runs.
    #[allow(clippy::too_many_arguments)]
    pub async fn copy_checked(
        &self,
        from: &NamespacePath,
        to: &NamespacePath,
        mode: MoveMode,
        depth: CopyDepth,
        pin: Option<NodePin>,
        hosts: &[HostId],
        actor: &Actor<'_>,
    ) -> Result<CopyOutcome, PoolError> {
        let now = self.namespace.now()?;
        let recursive = depth == CopyDepth::Infinity;
        let source = in_transaction(
            &self.reader,
            BEGIN_READ,
            async |conn: &mut SqliteConnection| {
                let source =
                    namespace::copy_snapshot_in(conn, from, pin, recursive, MAX_COPY_NODES).await?;
                // Fail before transferring anything if publishing would fail now.
                check_fence(actor, conn).await?;
                namespace::prepare_copy_destination_in(
                    conn, &source, from, to, mode, actor, false, now,
                )
                .await?;
                Ok::<_, PoolError>(source)
            },
        )
        .await?;

        // Dropped before the end, it hands what is staged to the cleanup.
        let mut guard = self.empty_guard();
        let mut staged: Vec<FileVersionId> = Vec::new();
        let mut bytes = 0u64;
        for entry in &source.entries {
            if let Some((version, size)) = entry.file {
                match self.copy_content(version, size, hosts, &mut guard).await {
                    Ok(copy) => {
                        staged.push(copy);
                        bytes += size;
                    }
                    Err(e) => {
                        self.abandon_all(&staged, &mut guard).await;
                        return Err(e);
                    }
                }
            }
        }

        let pool_id = self.pool_id;
        let published = in_transaction(
            &self.writer,
            BEGIN_WRITE,
            async |conn: &mut SqliteConnection| {
                check_fence(actor, conn).await?;
                let replaced = namespace::prepare_copy_destination_in(
                    conn, &source, from, to, mode, actor, true, now,
                )
                .await?;
                let mut versions = staged.iter();
                let (mut directories, mut files) = (0u64, 0u64);
                for entry in &source.entries {
                    let mut path = to.clone();
                    for name in &entry.relative {
                        path = path.join(name.clone());
                    }
                    if entry.file.is_some() {
                        let version = versions.next().ok_or_else(|| {
                            PoolError::Corrupt("copy staged fewer versions than files".into())
                        })?;
                        commit_checked_in(
                            conn,
                            pool_id,
                            *version,
                            &path,
                            CommitPrecondition::MustNotExist,
                            actor,
                            now,
                        )
                        .await?;
                        files += 1;
                    } else {
                        namespace::create_dir_in(conn, &path, actor, now).await?;
                        directories += 1;
                    }
                }
                let node = namespace::stat_in(conn, to).await?;
                Ok::<_, PoolError>(CopyOutcome {
                    node,
                    replaced,
                    directories,
                    files,
                    bytes,
                })
            },
        )
        .await;
        match published {
            Ok(_) => guard.disarm(),
            Err(_) => self.abandon_all(&staged, &mut guard).await,
        }
        published
    }

    /// Reads all of `version` and writes it again as a new staged version.
    async fn copy_content(
        &self,
        version: FileVersionId,
        size: u64,
        hosts: &[HostId],
        guard: &mut StagedGuard,
    ) -> Result<FileVersionId, PoolError> {
        let (sink, body) = tokio::io::duplex(COPY_PIPE_BYTES);
        let read = async move {
            let mut sink = sink;
            let result = self.read(version, 0..size, &mut sink).await;
            // Closing the pipe ends the body: a failed read makes it short.
            drop(sink);
            result
        };
        let write_guard = &mut *guard;
        let write = async move {
            let mut body = body;
            let result = self
                .write_guarded(hosts, size, &mut body, write_guard)
                .await;
            // A read still sending into a dead write gets a broken pipe.
            drop(body);
            result
        };
        match tokio::join!(read, write) {
            (Ok(_), Ok(staged)) => Ok(staged.version),
            (Err(e), Ok(staged)) => {
                // Not expected: a failed read leaves the body short.
                self.abandon_all(&[staged.version], guard).await;
                Err(e)
            }
            // The read failure is the cause; the write saw a short body.
            (Err(e), Err(_)) if !matches!(e, PoolError::Sink(_)) => Err(e),
            (_, Err(e)) => Err(e),
        }
    }

    /// Abandons staged versions after a failed copy. Objects that cannot be
    /// deleted now are retried by [`Pool::cleanup_abandoned`] and at the next
    /// open; a version that cannot be abandoned now stays in `guard`, for
    /// [`Pool::abandon_dropped`].
    async fn abandon_all(&self, versions: &[FileVersionId], guard: &mut StagedGuard) {
        for &version in versions {
            if self.abandon(version).await.is_ok() {
                guard.release(version);
            }
        }
    }
}
