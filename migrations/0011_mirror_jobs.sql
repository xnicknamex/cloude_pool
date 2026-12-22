-- no-transaction
-- Mirror jobs (M5-2, ADR 0013 section 3; owner approval 2026-12-21).
--
-- A committed version may gain shards on another host, but only through a
-- running mirror job for that version and host. `shard_objects` gains an
-- attempt number so a slot whose earlier attempt ended `absent` can be
-- planned again; at most one row per slot is not `absent`. Rows are still
-- never deleted, states still move forward only, and a commit still needs
-- one complete host.
--
-- The first line must stay first (see 0008): foreign keys can only be
-- switched off outside a transaction. SQLx records the migration after the
-- script, so every statement must also work on a migrated database.

PRAGMA foreign_keys = OFF;
BEGIN IMMEDIATE;

CREATE TABLE IF NOT EXISTS mirror_jobs (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id    INTEGER NOT NULL REFERENCES file_versions (id),
    host_id       INTEGER NOT NULL REFERENCES hosts (id),
    state         TEXT    NOT NULL
        CHECK (state IN ('queued', 'running', 'blocked', 'done', 'cancelled')),
    -- Policy generation the job was queued (or last retried) at.
    generation    INTEGER NOT NULL CHECK (generation >= 0),
    -- Shard attempt of the job's current or last run; 0 before its first.
    attempt       INTEGER NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    -- Why it is blocked, cancelled, or what it did.
    detail        TEXT    NOT NULL DEFAULT '',
    -- A blocked job is tried again from this time on.
    retry_at_ms   INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

-- One open job per version and host: a repeated request finds it.
CREATE UNIQUE INDEX IF NOT EXISTS mirror_jobs_open ON mirror_jobs (version_id, host_id)
    WHERE state IN ('queued', 'running', 'blocked');
CREATE INDEX IF NOT EXISTS mirror_jobs_state ON mirror_jobs (state, id);

-- A trigger on another table that names `shard_objects` makes the rename
-- fail; it is recreated unchanged below.
DROP TRIGGER IF EXISTS file_versions_commit_requires_complete_host;
DROP TABLE IF EXISTS shard_objects_new;

CREATE TABLE shard_objects_new (
    version_id INTEGER NOT NULL REFERENCES version_content (version_id),
    host_id INTEGER NOT NULL REFERENCES hosts (id),
    stripe INTEGER NOT NULL CHECK (stripe >= 0),
    shard_index INTEGER NOT NULL CHECK (shard_index BETWEEN 0 AND 4),
    account_id INTEGER NOT NULL REFERENCES accounts (id),
    object_name TEXT NOT NULL,
    object_len INTEGER NOT NULL CHECK (object_len > 0),
    state TEXT NOT NULL CHECK (state IN ('planned', 'stored', 'absent')),
    mac BLOB CHECK (mac IS NULL OR length(mac) = 32),
    -- 0 for the version's write; n > 0 for the nth mirror attempt.
    attempt INTEGER NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    CHECK (state <> 'stored' OR mac IS NOT NULL),
    PRIMARY KEY (version_id, host_id, stripe, shard_index, attempt)
);

INSERT INTO shard_objects_new (version_id, host_id, stripe, shard_index, account_id,
    object_name, object_len, state, mac, attempt)
SELECT version_id, host_id, stripe, shard_index, account_id, object_name, object_len,
    state, mac, 0
FROM shard_objects;
DROP TABLE shard_objects;
ALTER TABLE shard_objects_new RENAME TO shard_objects;

CREATE INDEX shard_objects_account ON shard_objects (account_id);
-- At most one row per slot that may exist, and one per object.
CREATE UNIQUE INDEX shard_objects_live_slot
    ON shard_objects (version_id, host_id, stripe, shard_index) WHERE state <> 'absent';
CREATE UNIQUE INDEX shard_objects_live_object
    ON shard_objects (account_id, object_name) WHERE state <> 'absent';

-- A version's write plans attempt 0 while it is staged; a mirror job plans
-- its own attempt for a committed version on its host.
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
                          AND j.state = 'running' AND j.attempt = NEW.attempt)));
    SELECT RAISE(ABORT, 'storage invariant: a shard account must belong to its host')
    WHERE (SELECT host_id FROM accounts WHERE id = NEW.account_id) IS NOT NEW.host_id;
    SELECT RAISE(ABORT, 'storage invariant: shards are planned before any upload')
    WHERE NEW.state <> 'planned';
    SELECT RAISE(ABORT, 'storage invariant: two indexes of a stripe on one account')
    WHERE EXISTS (SELECT 1 FROM shard_objects
                  WHERE version_id = NEW.version_id AND host_id = NEW.host_id
                    AND stripe = NEW.stripe AND account_id = NEW.account_id
                    AND state <> 'absent');
END;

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
                          AND j.state = 'running' AND j.attempt = NEW.attempt)));
END;

CREATE TRIGGER shard_objects_no_delete
BEFORE DELETE ON shard_objects
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: shard rows are never deleted');
END;

-- Unchanged from 0004.
CREATE TRIGGER file_versions_commit_requires_complete_host
BEFORE UPDATE OF state ON file_versions
WHEN NEW.state = 'committed'
 AND EXISTS (SELECT 1 FROM version_content WHERE version_id = NEW.id)
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: no host holds every shard of this version')
    WHERE NOT EXISTS (
        SELECT 1 FROM shard_objects s
        WHERE s.version_id = NEW.id AND s.state = 'stored'
        GROUP BY s.host_id
        HAVING COUNT(*) = (SELECT stripe_count * (data_shards + parity_shards)
                           FROM version_content WHERE version_id = NEW.id));
END;

-- A running mirror job reserves space on the accounts of its host.
DROP TRIGGER IF EXISTS capacity_reservations_require_staged;
CREATE TRIGGER capacity_reservations_require_staged
BEFORE INSERT ON capacity_reservations
WHEN (SELECT state FROM file_versions WHERE id = NEW.version_id) IS NOT 'staged'
 AND NOT EXISTS (SELECT 1 FROM mirror_jobs j JOIN accounts a ON a.host_id = j.host_id
                 WHERE j.version_id = NEW.version_id AND a.id = NEW.account_id
                   AND j.state = 'running')
BEGIN
    SELECT RAISE(ABORT, 'capacity can only be reserved for a staged version or a running mirror job');
END;

-- Abort, and so roll back, if any reference in the database is broken.
CREATE TEMP TABLE m11_guard (violations INTEGER NOT NULL CHECK (violations = 0));
INSERT INTO m11_guard SELECT count(*) FROM pragma_foreign_key_check;
DROP TABLE temp.m11_guard;

COMMIT;
PRAGMA foreign_keys = ON;
