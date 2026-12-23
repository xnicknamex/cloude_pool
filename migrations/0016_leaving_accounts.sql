-- Draining an account and declaring one lost (M6-5, ADR 0014 section 6).

-- Accounts whose shards are being moved to other accounts of their host:
-- a drain (`accounts.lifecycle` is 'draining') or a declared loss
-- ('declared_lost'). A paused drain moves nothing.
CREATE TABLE account_leaving (
    account_id INTEGER PRIMARY KEY REFERENCES accounts (id),
    reason     TEXT    NOT NULL CHECK (reason IN ('drain', 'loss')),
    paused     INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
    -- When it was started or last resumed.
    since_ms   INTEGER NOT NULL
);

-- `mirror_jobs` gains the kind 'move'; everything else is as in 0011 and
-- 0012. Triggers of other tables that name it make the rename fail, so they
-- go first and are created again below. No table references it.
DROP TRIGGER shard_objects_insert_rules;
DROP TRIGGER shard_objects_update_rules;
DROP TRIGGER capacity_reservations_require_staged;

CREATE TABLE mirror_jobs_new (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id    INTEGER NOT NULL REFERENCES file_versions (id),
    host_id       INTEGER NOT NULL REFERENCES hosts (id),
    kind          TEXT    NOT NULL DEFAULT 'copy'
        CHECK (kind IN ('copy', 'repair', 'remove', 'move')),
    state         TEXT    NOT NULL
        CHECK (state IN ('queued', 'running', 'blocked', 'done', 'cancelled')),
    generation    INTEGER NOT NULL CHECK (generation >= 0),
    attempt       INTEGER NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    detail        TEXT    NOT NULL DEFAULT '',
    retry_at_ms   INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
INSERT INTO mirror_jobs_new (id, version_id, host_id, kind, state, generation, attempt, detail,
    retry_at_ms, created_at_ms, updated_at_ms)
SELECT id, version_id, host_id, kind, state, generation, attempt, detail, retry_at_ms,
    created_at_ms, updated_at_ms
FROM mirror_jobs;
DROP TABLE mirror_jobs;
ALTER TABLE mirror_jobs_new RENAME TO mirror_jobs;
CREATE UNIQUE INDEX mirror_jobs_open ON mirror_jobs (version_id, host_id)
    WHERE state IN ('queued', 'running', 'blocked');
CREATE INDEX mirror_jobs_state ON mirror_jobs (state, id);

-- While a shard moves, its slot has two rows: the stored one, and the
-- planned one on the new account. The transaction that stores the new one
-- first marks the old one as retiring, so at most one ever counts.
DROP INDEX shard_objects_live_slot;
CREATE UNIQUE INDEX shard_objects_counted_slot
    ON shard_objects (version_id, host_id, stripe, shard_index)
    WHERE state = 'stored' AND retiring = 0;
CREATE UNIQUE INDEX shard_objects_planned_slot
    ON shard_objects (version_id, host_id, stripe, shard_index)
    WHERE state = 'planned' AND retiring = 0;

-- As in 0012, plus the rule for a slot that already has a row.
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
    -- Only a move plans a slot that is still stored elsewhere. What waits
    -- for its delete on a lost account may wait forever and is no obstacle.
    SELECT RAISE(ABORT, 'storage invariant: the slot already has a shard')
    WHERE EXISTS (SELECT 1 FROM shard_objects s
                  WHERE s.version_id = NEW.version_id AND s.host_id = NEW.host_id
                    AND s.stripe = NEW.stripe AND s.shard_index = NEW.shard_index
                    AND s.state <> 'absent'
                    AND NOT (s.retiring = 1 AND EXISTS (
                        SELECT 1 FROM accounts a
                        WHERE a.id = s.account_id AND a.lifecycle = 'declared_lost'))
                    AND NOT (s.state = 'stored' AND s.retiring = 0 AND EXISTS (
                        SELECT 1 FROM mirror_jobs j
                        WHERE j.version_id = NEW.version_id AND j.host_id = NEW.host_id
                          AND j.kind = 'move' AND j.state = 'running')));
END;

-- As in 0012, except that an upload with an unknown outcome on a lost
-- account can be given up without a job.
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
    SELECT RAISE(ABORT, 'storage invariant: only a running repair, removal, or move retires shards')
    WHERE NEW.retiring > OLD.retiring
      AND NOT EXISTS (SELECT 1 FROM mirror_jobs j
                      WHERE j.version_id = NEW.version_id AND j.host_id = NEW.host_id
                        AND j.kind <> 'copy' AND j.state = 'running')
      AND NOT (OLD.state = 'planned' AND EXISTS (
                      SELECT 1 FROM accounts a
                      WHERE a.id = NEW.account_id AND a.lifecycle = 'declared_lost'));
END;

-- Unchanged from 0011.
CREATE TRIGGER capacity_reservations_require_staged
BEFORE INSERT ON capacity_reservations
WHEN (SELECT state FROM file_versions WHERE id = NEW.version_id) IS NOT 'staged'
 AND NOT EXISTS (SELECT 1 FROM mirror_jobs j JOIN accounts a ON a.host_id = j.host_id
                 WHERE j.version_id = NEW.version_id AND a.id = NEW.account_id
                   AND j.state = 'running')
BEGIN
    SELECT RAISE(ABORT, 'capacity can only be reserved for a staged version or a running mirror job');
END;
