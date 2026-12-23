-- Reclaiming the objects of deleted files (M6-6, ADR 0014 section 7).

-- Days an object outlives its file, or an orphan its discovery.
ALTER TABLE upkeep_settings ADD COLUMN grace_days INTEGER NOT NULL DEFAULT 7
    CHECK (grace_days BETWEEN 1 AND 365);
-- The latest restore after which the owner allowed reclamation. After a
-- newer one nothing is reclaimed: the restored metadata may be older than
-- the objects.
ALTER TABLE upkeep_settings ADD COLUMN reclaim_after_restore INTEGER NOT NULL DEFAULT 0;

-- Objects with this pool's names that no row names, and when they were
-- first found. An entry goes when its object is deleted or named again.
CREATE TABLE orphan_objects (
    account_id    INTEGER NOT NULL REFERENCES accounts (id),
    object_name   TEXT    NOT NULL,
    first_seen_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, object_name)
) WITHOUT ROWID;

-- Deletes still to be confirmed.
CREATE INDEX shard_objects_retiring ON shard_objects (version_id, host_id)
    WHERE retiring = 1 AND state <> 'absent';
CREATE INDEX nodes_deleted ON nodes (deleted_at_ms) WHERE deleted_at_ms IS NOT NULL;

-- As in 0016, except that the shards of a deleted file can be retired
-- without a job.
DROP TRIGGER shard_objects_update_rules;
CREATE TRIGGER shard_objects_update_rules
BEFORE UPDATE ON shard_objects
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: shard identity is immutable')
    WHERE NEW.version_id IS NOT OLD.version_id OR NEW.host_id IS NOT OLD.host_id
       OR NEW.stripe IS NOT OLD.stripe OR NEW.shard_index IS NOT OLD.shard_index
       OR NEW.account_id IS NOT OLD.account_id OR NEW.object_name IS NOT OLD.object_name
       OR NEW.object_len IS NOT OLD.object_len OR NEW.attempt IS NOT OLD.attempt;
    SELECT RAISE(ABORT, 'storage invariant: shard state moves forward only')
    WHERE NOT (NEW.state = OLD.state
               OR (OLD.state = 'planned' AND NEW.state IN ('stored', 'absent'))
               OR (OLD.state = 'stored' AND NEW.state = 'absent'));
    SELECT RAISE(ABORT, 'storage invariant: only a write or a running mirror job stores shards')
    WHERE NEW.state = 'stored' AND OLD.state <> 'stored'
      AND NOT (
        (SELECT state FROM file_versions WHERE id = NEW.version_id) = 'staged'
        OR ((SELECT state FROM file_versions WHERE id = NEW.version_id) = 'committed'
            AND EXISTS (SELECT 1 FROM mirror_jobs j
                        WHERE j.version_id = NEW.version_id AND j.host_id = NEW.host_id
                          AND j.kind <> 'remove'
                          AND j.state = 'running' AND j.attempt = NEW.attempt)));
    SELECT RAISE(ABORT, 'storage invariant: a shard being retired never counts again')
    WHERE NEW.retiring < OLD.retiring
       OR (OLD.retiring = 1 AND NEW.state = 'stored' AND OLD.state <> 'stored');
    SELECT RAISE(ABORT, 'storage invariant: only a running repair, removal, or move, or the deletion of the file, retires shards')
    WHERE NEW.retiring > OLD.retiring
      AND NOT EXISTS (SELECT 1 FROM mirror_jobs j
                      WHERE j.version_id = NEW.version_id AND j.host_id = NEW.host_id
                        AND j.kind <> 'copy' AND j.state = 'running')
      AND NOT (OLD.state = 'planned' AND EXISTS (
                      SELECT 1 FROM accounts a
                      WHERE a.id = NEW.account_id AND a.lifecycle = 'declared_lost'))
      AND NOT EXISTS (SELECT 1 FROM file_versions v JOIN nodes n ON n.id = v.node_id
                      WHERE v.id = NEW.version_id AND v.state = 'committed'
                        AND n.deleted_at_ms IS NOT NULL);
END;
