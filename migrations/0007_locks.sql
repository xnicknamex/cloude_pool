-- M3-2: persistent WebDAV write locks (ADR 0011 section 2).
--
-- Exclusive write locks only. A lock belongs to the credential that created
-- it: one browser session or one device. It is live while it has not expired
-- and that credential is neither revoked nor expired; the service checks
-- this on every read of the table, so revoking a device or restoring a
-- backup (which revokes every credential) releases its locks without
-- touching this table. Dead rows are pruned by the service.
--
-- A lock names its root by node id. Locks do not move with their node: the
-- service deletes the locks rooted in a subtree it moves or deletes.

CREATE TABLE dav_locks (
    -- "urn:uuid:" followed by a random (version 4) UUID.
    token TEXT PRIMARY KEY CHECK (length(token) = 45 AND token LIKE 'urn:uuid:%'),
    node_id INTEGER NOT NULL REFERENCES nodes (id),
    depth TEXT NOT NULL CHECK (depth IN ('0', 'infinity')),
    -- The client's owner description, stored verbatim and returned in lock
    -- discovery; it carries no authority.
    owner TEXT CHECK (owner IS NULL OR length(CAST(owner AS BLOB)) <= 4096),
    session_id INTEGER REFERENCES sessions (id),
    device_id INTEGER REFERENCES devices (id),
    created_at_ms INTEGER NOT NULL,
    timeout_s INTEGER NOT NULL CHECK (timeout_s BETWEEN 1 AND 86400),
    expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms > created_at_ms),
    CHECK ((session_id IS NULL) <> (device_id IS NULL))
);

CREATE INDEX dav_locks_node ON dav_locks (node_id);

CREATE TRIGGER dav_locks_root_live
BEFORE INSERT ON dav_locks
BEGIN
    SELECT RAISE(ABORT, 'lock invariant: a lock root must be a live node')
    WHERE NOT EXISTS (SELECT 1 FROM nodes WHERE id = NEW.node_id AND deleted_at_ms IS NULL);
END;

CREATE TRIGGER dav_locks_identity_immutable
BEFORE UPDATE OF token, node_id, depth, owner, session_id, device_id, created_at_ms ON dav_locks
BEGIN
    SELECT RAISE(ABORT, 'lock invariant: only a lock''s timeout and expiry change');
END;
