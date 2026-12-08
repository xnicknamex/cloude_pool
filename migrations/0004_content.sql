-- File content (M1b-4): the pool identity, per-version format parameters,
-- and one row per planned shard object per host.
--
-- A shard row is written in the same transaction that stages the version
-- and reserves its capacity, before any upload: it is the durable upload
-- intent. Object names are deterministic, so a row names every object the
-- pool may have created, and only such objects are ever deleted.
--
-- Row states: 'planned' (an upload may or may not have published it),
-- 'stored' (published with the expected length and MAC), 'absent' (known not
-- to exist: the upload failed before storing, or the object was deleted).

CREATE TABLE pool_identity (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    pool_id BLOB NOT NULL CHECK (length(pool_id) = 16)
);

-- SQLite's randomness comes from the operating system's generator. The id
-- only needs to be unique; it is not secret.
INSERT INTO pool_identity (singleton, pool_id) VALUES (1, randomblob(16));

CREATE TRIGGER pool_identity_immutable
BEFORE UPDATE ON pool_identity
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: the pool identity is immutable');
END;

CREATE TRIGGER pool_identity_no_delete
BEFORE DELETE ON pool_identity
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: the pool identity is immutable');
END;

-- Format parameters of a non-empty version. Empty versions have no row.
CREATE TABLE version_content (
    version_id INTEGER PRIMARY KEY REFERENCES file_versions (id),
    key_id INTEGER NOT NULL CHECK (key_id BETWEEN 0 AND 4294967295),
    salt BLOB NOT NULL CHECK (length(salt) = 32),
    data_shards INTEGER NOT NULL,
    parity_shards INTEGER NOT NULL,
    frames_per_stripe INTEGER NOT NULL CHECK (frames_per_stripe BETWEEN 1 AND 4096),
    stripe_count INTEGER NOT NULL CHECK (stripe_count >= 1),
    CHECK ((data_shards = 1 AND parity_shards = 2) OR (data_shards = 3 AND parity_shards = 2))
);

CREATE TRIGGER version_content_requires_staged
BEFORE INSERT ON version_content
WHEN (SELECT state FROM file_versions WHERE id = NEW.version_id) IS NOT 'staged'
    OR (SELECT size_bytes FROM file_versions WHERE id = NEW.version_id) = 0
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: content belongs to a staged, non-empty version');
END;

CREATE TRIGGER version_content_immutable
BEFORE UPDATE ON version_content
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: version content parameters are immutable');
END;

CREATE TRIGGER version_content_no_delete
BEFORE DELETE ON version_content
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: version content is never deleted');
END;

CREATE TABLE shard_objects (
    version_id INTEGER NOT NULL REFERENCES version_content (version_id),
    host_id INTEGER NOT NULL REFERENCES hosts (id),
    stripe INTEGER NOT NULL CHECK (stripe >= 0),
    shard_index INTEGER NOT NULL CHECK (shard_index BETWEEN 0 AND 4),
    account_id INTEGER NOT NULL REFERENCES accounts (id),
    object_name TEXT NOT NULL,
    object_len INTEGER NOT NULL CHECK (object_len > 0),
    state TEXT NOT NULL CHECK (state IN ('planned', 'stored', 'absent')),
    mac BLOB CHECK (mac IS NULL OR length(mac) = 32),
    CHECK (state <> 'stored' OR mac IS NOT NULL),
    PRIMARY KEY (version_id, host_id, stripe, shard_index),
    UNIQUE (account_id, object_name)
);

CREATE INDEX shard_objects_account ON shard_objects (account_id);

-- Rows are planned only for a staged version, on an account of the row's host,
-- and two indexes of one stripe never share an account on a host.
CREATE TRIGGER shard_objects_insert_rules
BEFORE INSERT ON shard_objects
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: shards are planned only for a staged version')
    WHERE (SELECT state FROM file_versions WHERE id = NEW.version_id) IS NOT 'staged';
    SELECT RAISE(ABORT, 'storage invariant: a shard account must belong to its host')
    WHERE (SELECT host_id FROM accounts WHERE id = NEW.account_id) IS NOT NEW.host_id;
    SELECT RAISE(ABORT, 'storage invariant: shards are planned before any upload')
    WHERE NEW.state <> 'planned';
    SELECT RAISE(ABORT, 'storage invariant: two indexes of a stripe on one account')
    WHERE EXISTS (SELECT 1 FROM shard_objects
                  WHERE version_id = NEW.version_id AND host_id = NEW.host_id
                    AND stripe = NEW.stripe AND account_id = NEW.account_id);
END;

-- Identity is immutable; states only move forward (planned -> stored ->
-- absent, or planned -> absent), and only a staged version gains copies.
CREATE TRIGGER shard_objects_update_rules
BEFORE UPDATE ON shard_objects
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: shard identity is immutable')
    WHERE NEW.version_id IS NOT OLD.version_id OR NEW.host_id IS NOT OLD.host_id
       OR NEW.stripe IS NOT OLD.stripe OR NEW.shard_index IS NOT OLD.shard_index
       OR NEW.account_id IS NOT OLD.account_id OR NEW.object_name IS NOT OLD.object_name
       OR NEW.object_len IS NOT OLD.object_len;
    SELECT RAISE(ABORT, 'storage invariant: shard state moves forward only')
    WHERE NOT (NEW.state = OLD.state
               OR (OLD.state = 'planned' AND NEW.state IN ('stored', 'absent'))
               OR (OLD.state = 'stored' AND NEW.state = 'absent'));
    SELECT RAISE(ABORT, 'storage invariant: only a staged version gains stored shards')
    WHERE NEW.state = 'stored' AND OLD.state <> 'stored'
      AND (SELECT state FROM file_versions WHERE id = NEW.version_id) IS NOT 'staged';
END;

CREATE TRIGGER shard_objects_no_delete
BEFORE DELETE ON shard_objects
BEGIN
    SELECT RAISE(ABORT, 'storage invariant: shard rows are never deleted');
END;

-- Default acknowledgement (ADR 0001): a version with content commits only
-- when one host holds every k+m shard of every stripe.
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
