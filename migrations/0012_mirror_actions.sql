-- Owner actions on mirrors (M5-3, ADR 0013 section 4).
--
-- A job copies (the reconciler's), repairs (the owner asked: check every
-- shard, then fill), or removes (retire the host's copy of an excluded
-- file). One open job per version and host still holds across kinds.
ALTER TABLE mirror_jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'copy'
    CHECK (kind IN ('copy', 'repair', 'remove'));

-- 1 from just before the object's delete is first sent: whatever becomes of
-- that delete, the shard no longer counts as a copy. It never goes back to
-- 0; the row ends `absent` once the delete is confirmed.
ALTER TABLE shard_objects ADD COLUMN retiring INTEGER NOT NULL DEFAULT 0
    CHECK (retiring IN (0, 1));

-- As in 0011, except that a job that removes never adds shards.
DROP TRIGGER shard_objects_insert_rules;
CREATE TRIGGER shard_objects_insert_rules
BEFORE INSERT ON shard_objects
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: shards are planned only by a write or a running mirror job')
    WHERE NOT (
        ((SELECT state FROM file_versions WHERE id = NEW.version_id) = 'staged'
         AND NEW.attempt = 0)
        OR ((SELECT state FROM file_versions WHERE id = NEW.version_id) = 'committed'
            AND NEW.attempt > 0
            AND EXISTS (SELECT 1 FROM mirror_jobs j
                        WHERE j.version_id = NEW.version_id AND j.host_id = NEW.host_id
                          AND j.kind <> 'remove'
                          AND j.state = 'running' AND j.attempt = NEW.attempt)));
    SELECT RAISE(ABORT, 'storage invariant: a shard account must belong to its host')
    WHERE (SELECT host_id FROM accounts WHERE id = NEW.account_id) IS NOT NEW.host_id;
    SELECT RAISE(ABORT, 'storage invariant: shards are planned before any upload')
    WHERE NEW.state <> 'planned' OR NEW.retiring <> 0;
    SELECT RAISE(ABORT, 'storage invariant: two indexes of a stripe on one account')
    WHERE EXISTS (SELECT 1 FROM shard_objects
                  WHERE version_id = NEW.version_id AND host_id = NEW.host_id
                    AND stripe = NEW.stripe AND account_id = NEW.account_id
                    AND state <> 'absent');
END;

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
    SELECT RAISE(ABORT, 'storage invariant: only a running repair or removal retires shards')
    WHERE NEW.retiring > OLD.retiring
      AND NOT EXISTS (SELECT 1 FROM mirror_jobs j
                      WHERE j.version_id = NEW.version_id AND j.host_id = NEW.host_id
                        AND j.kind <> 'copy' AND j.state = 'running');
END;
