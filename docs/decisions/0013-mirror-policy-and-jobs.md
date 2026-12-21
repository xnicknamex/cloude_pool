# ADR 0013 - Mirror policy and reconciliation jobs

Status: **accepted (owner decisions 2026-12-21, issue #21); M5-1
implemented.** Implementation decisions within
`docs/namespace-and-mirrors.md` sections 2-7, ADR 0006 (placement), and
ADR 0007 (write path). Slices: M5-1 policy model (#22), M5-2 jobs (#23),
M5-3 admin actions (#24), M5-4 pages (#25).

## 1. Owner decisions (issue #21)

1. **Explicit rows.** One row per explicit choice
   `(node, host, include | exclude)`; no row means inherit. The root's
   includes are the pool's default targets. One pool-wide policy
   generation.
2. **`min_complete_mirrors` = 2.** A removal retires the copies of a
   host only while at least two other complete mirrors of every affected
   retained version survive. With two hosts, removing one is refused.
   Writes are unchanged: one complete host acknowledges (ADR 0007).
3. **New hosts: always offered.** Creating a host offers a root include
   with a backfill preview; nothing is copied before the owner confirms.
   Manual "Start mirroring" of one file or directory to a host is M5-3.
4. **Jobs: configurable now.** Durable job rows with idempotency keys;
   the number of files mirrored at once is a setting (1-16, default 2).

## 2. Policy model (M5-1, migration 0010, `src/namespace/policy.rs`)

- `mirror_choices (node_id, host_id, choice)`, primary key
  `(node_id, host_id)`. Choices stay attached to stable node ids, so a
  move keeps them; a deleted node keeps its last choices for work that
  still names it.
- Effective targets: the choices of the node's ancestors applied from
  the root down, then its own (one recursive query). A new child
  therefore follows its parent's current choices, now and later.
- At the root, where nothing is inherited, an exclude is stored as no
  choice.
- Every change (`Namespace::set_mirror_choice`, a new host) raises
  `mirror_settings.generation` in the same transaction; the setter checks
  the session fence like every namespace change.
- `mirror_settings` also holds `min_complete_mirrors` (2) and `workers`
  (2) for M5-2/M5-3.
- Policies name hosts, never plugins: a host whose accounts lack their
  plugin keeps its targets (`tests/availability.rs`).

**Writes.** A new version goes to the effective targets of its path
(`Namespace::write_targets`): an existing file's own, or for a new name
its parent's. COPY uses the destination parent's targets, since the copy
is a new node. With no target the write is refused (`NoMirrorTarget`,
WebDAV 507) before anything is staged. A policy change after the targets
were read is reconciled by the jobs of M5-2, not by the write.

**Moves.** Metadata only: the node keeps its own choices and inherits the
rest from the new parent. A move that would take away the node's last
target is refused in the move's transaction (`NoMirrorTarget`, 507); a
pool without hosts still moves freely. Copies on hosts the node no longer
targets stay until M5-2/M5-3 reconcile them.

**Upgrade.** Before migration 0010 every version went to every host. The
migration makes every existing host an explicit root include, so
existing pools keep that behavior. `Registry::create_host` adds the new
host as a root include in the same transaction (generation +1); M5-4
turns that into the confirmed offer of decision 3, with backfill by M5-2.

**Not in M5-1.** No backfill or removal of copies, no blocked reasons, no
policy pages. The file page still lists every host and shows an
intentionally excluded host as "no copy"; M5-4 separates desired and
actual copies there.
