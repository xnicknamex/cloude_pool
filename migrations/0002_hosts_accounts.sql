-- Hosts and their storage accounts (M1b-2).
--
-- Hosts may have any number of accounts; nothing here relates one host's
-- account count to another's. Rows are never hard-deleted: placements and
-- history will reference them. Account lifecycle is persisted separately from
-- authentication, reachability, and capacity, which are observations kept
-- elsewhere (M6), so conditions can coexist.

CREATE TABLE hosts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 64),
    label_key TEXT NOT NULL UNIQUE,
    -- Correlated-risk label, for example the provider; two hosts with the same
    -- failure domain are not independent copies.
    failure_domain TEXT NOT NULL CHECK (length(failure_domain) BETWEEN 1 AND 64),
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE accounts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host_id INTEGER NOT NULL REFERENCES hosts (id),
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 64),
    label_key TEXT NOT NULL,
    lifecycle TEXT NOT NULL DEFAULT 'active'
        CHECK (lifecycle IN ('active', 'disabled', 'draining', 'declared_lost', 'removed')),
    backend TEXT NOT NULL CHECK (backend IN ('localdisk')),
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

CREATE INDEX accounts_host ON accounts (host_id);

CREATE TRIGGER hosts_no_hard_delete
BEFORE DELETE ON hosts
BEGIN
    SELECT RAISE(ABORT, 'hosts are never hard-deleted');
END;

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
