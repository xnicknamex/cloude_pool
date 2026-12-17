-- no-transaction
-- Accounts of plugins other than localdisk (M4-0b, ADR 0012 section 11).
--
-- SQLite cannot relax a CHECK in place, so `accounts` is rebuilt; its only
-- change is the CHECK on `backend`. Plugin data lives in new tables.
--
-- The first line must stay first: SQLx then runs this script outside its own
-- transaction, the only place where foreign keys can be switched off. SQLx
-- records the migration after the script, so a crash in between runs it
-- again: every statement must also work on an already migrated database.

PRAGMA foreign_keys = OFF;
BEGIN IMMEDIATE;

-- The rebuild would lower the AUTOINCREMENT mark to the highest existing id.
CREATE TEMP TABLE m8_seq AS
SELECT seq FROM sqlite_sequence WHERE name = 'accounts';

-- Triggers on other tables that query `accounts` make the rename fail.
DROP TRIGGER IF EXISTS shard_objects_insert_rules;
DROP TRIGGER IF EXISTS account_storage_matches_account;

CREATE TABLE accounts_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host_id INTEGER NOT NULL REFERENCES hosts (id),
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 64),
    label_key TEXT NOT NULL,
    lifecycle TEXT NOT NULL DEFAULT 'active'
        CHECK (lifecycle IN ('active', 'disabled', 'draining', 'declared_lost', 'removed')),
    -- Coarse: the exact plugin id grammar is enforced in Rust.
    backend TEXT NOT NULL CHECK (backend = 'localdisk' OR (length(backend) BETWEEN 3 AND 64
        AND backend GLOB '*.*' AND backend NOT GLOB '*[^a-z0-9.-]*')),
    -- Localdisk simulation settings; NULL limits mean unknown, not unlimited.
    localdisk_root TEXT UNIQUE,
    localdisk_quota_bytes INTEGER CHECK (localdisk_quota_bytes >= 0),
    localdisk_max_objects INTEGER CHECK (localdisk_max_objects >= 0),
    localdisk_max_object_bytes INTEGER CHECK (localdisk_max_object_bytes > 0),
    created_at_ms INTEGER NOT NULL,
    UNIQUE (host_id, label_key),
    CHECK ((backend = 'localdisk') = (localdisk_root IS NOT NULL)),
    CHECK (backend = 'localdisk' OR (localdisk_quota_bytes IS NULL
        AND localdisk_max_objects IS NULL AND localdisk_max_object_bytes IS NULL))
);

INSERT INTO accounts_new SELECT * FROM accounts;
DROP TABLE accounts;
ALTER TABLE accounts_new RENAME TO accounts;

-- No saved mark means no account was ever added.
UPDATE sqlite_sequence SET seq = COALESCE((SELECT seq FROM temp.m8_seq), 0)
WHERE name = 'accounts';

-- Unchanged from 0002 and 0004.
CREATE INDEX accounts_host ON accounts (host_id);

CREATE TRIGGER accounts_no_hard_delete
BEFORE DELETE ON accounts
BEGIN
    SELECT RAISE(ABORT, 'accounts are never hard-deleted');
END;

CREATE TRIGGER accounts_identity_immutable
BEFORE UPDATE OF host_id, backend, localdisk_root ON accounts
WHEN NEW.host_id IS NOT OLD.host_id
    OR NEW.backend IS NOT OLD.backend
    OR NEW.localdisk_root IS NOT OLD.localdisk_root
BEGIN
    SELECT RAISE(ABORT, 'an account''s host, backend, and root are immutable');
END;

CREATE TRIGGER accounts_removed_is_final
BEFORE UPDATE OF lifecycle ON accounts
WHEN OLD.lifecycle = 'removed' AND NEW.lifecycle IS NOT 'removed'
BEGIN
    SELECT RAISE(ABORT, 'a removed account cannot return');
END;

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

-- Identity of every account whose plugin is not localdisk.
CREATE TABLE IF NOT EXISTS account_storage (
    account_id INTEGER PRIMARY KEY REFERENCES accounts (id),
    plugin_id TEXT NOT NULL CHECK (plugin_id <> 'localdisk'),
    -- Canonical location, derived by the plugin without network access.
    storage_identity TEXT NOT NULL CHECK (length(storage_identity) > 0),
    -- How the plugin maps object names to provider objects.
    layout INTEGER NOT NULL CHECK (layout >= 0),
    -- The provider's stable principal; NULL until confirmed, then fixed.
    provider_account TEXT CHECK (length(provider_account) > 0),
    UNIQUE (plugin_id, storage_identity),
    -- One pool account per provider account; several may be unconfirmed.
    UNIQUE (plugin_id, provider_account)
);

CREATE TRIGGER account_storage_matches_account
BEFORE INSERT ON account_storage
WHEN (SELECT backend FROM accounts WHERE id = NEW.account_id) IS NOT NEW.plugin_id
BEGIN
    SELECT RAISE(ABORT, 'account storage must name the plugin of its account');
END;

CREATE TRIGGER IF NOT EXISTS account_storage_immutable
BEFORE UPDATE ON account_storage
WHEN NEW.account_id IS NOT OLD.account_id
    OR NEW.plugin_id IS NOT OLD.plugin_id
    OR NEW.storage_identity IS NOT OLD.storage_identity
    OR NEW.layout IS NOT OLD.layout
    OR (OLD.provider_account IS NOT NULL
        AND NEW.provider_account IS NOT OLD.provider_account)
BEGIN
    SELECT RAISE(ABORT, 'account storage is immutable once known');
END;

CREATE TRIGGER IF NOT EXISTS account_storage_no_delete
BEFORE DELETE ON account_storage
BEGIN
    SELECT RAISE(ABORT, 'account storage is never deleted');
END;

-- Plugin settings as canonical text. Referencing `account_storage` keeps
-- localdisk accounts out: their settings are columns of `accounts`.
CREATE TABLE IF NOT EXISTS account_settings (
    account_id INTEGER PRIMARY KEY REFERENCES account_storage (account_id),
    settings TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

-- Abort, and so roll back, if any reference in the database is broken.
CREATE TEMP TABLE m8_guard (violations INTEGER NOT NULL CHECK (violations = 0));
INSERT INTO m8_guard SELECT count(*) FROM pragma_foreign_key_check;
DROP TABLE temp.m8_guard;
DROP TABLE temp.m8_seq;

COMMIT;
PRAGMA foreign_keys = ON;
