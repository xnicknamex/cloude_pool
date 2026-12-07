-- M1a: persistent namespace (directories, files) and minimal file versions.
--
-- The service layer (src/namespace) is the primary enforcement point. The
-- constraints and triggers below are a backstop so that a service bug cannot
-- silently corrupt the tree. Cycle prevention is service-only because SQLite
-- does not allow recursive CTEs inside trigger bodies.

CREATE TABLE nodes (
    -- AUTOINCREMENT: IDs are never reused, even after a tombstone. Future
    -- mirror overrides, jobs, and tombstone checks key on stable node IDs.
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    -- NULL only for the single root directory.
    parent_id          INTEGER REFERENCES nodes (id),
    -- Name exactly as supplied by the caller (empty only for the root).
    name               TEXT    NOT NULL,
    -- Comparison key: NFC + lowercase (see namespace::path::Name::key).
    name_key           TEXT    NOT NULL,
    kind               TEXT    NOT NULL CHECK (kind IN ('directory', 'file')),
    -- Visible committed version of a file; always NULL for directories.
    current_version_id INTEGER REFERENCES file_versions (id),
    created_at_ms      INTEGER NOT NULL,
    modified_at_ms     INTEGER NOT NULL,
    -- Non-NULL marks a tombstone. Nodes are never hard-deleted in M1a.
    deleted_at_ms      INTEGER,
    CHECK (parent_id IS NOT NULL OR (kind = 'directory' AND name = '' AND deleted_at_ms IS NULL)),
    CHECK (parent_id IS NULL OR (name <> '' AND name_key <> '')),
    CHECK ((kind = 'file') = (current_version_id IS NOT NULL))
);

-- At most one root.
CREATE UNIQUE INDEX nodes_single_root ON nodes ((parent_id IS NULL)) WHERE parent_id IS NULL;

-- Unique live names within a directory; tombstoned names can be reused.
CREATE UNIQUE INDEX nodes_live_sibling_name
    ON nodes (parent_id, name_key) WHERE deleted_at_ms IS NULL;

CREATE TABLE file_versions (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    -- Assigned when the version is committed at a path.
    node_id         INTEGER REFERENCES nodes (id),
    state           TEXT    NOT NULL CHECK (state IN ('staged', 'committed', 'abandoned')),
    size_bytes      INTEGER NOT NULL CHECK (size_bytes >= 0),
    created_at_ms   INTEGER NOT NULL,
    committed_at_ms INTEGER,
    CHECK ((state = 'committed') = (node_id IS NOT NULL)),
    CHECK ((state = 'committed') = (committed_at_ms IS NOT NULL))
);

CREATE INDEX file_versions_node ON file_versions (node_id);

-- The root directory. Its ID is 1 in a fresh database.
INSERT INTO nodes (parent_id, name, name_key, kind, current_version_id, created_at_ms, modified_at_ms)
VALUES (NULL, '', '', 'directory', NULL,
        CAST(unixepoch('subsec') * 1000 AS INTEGER),
        CAST(unixepoch('subsec') * 1000 AS INTEGER));

CREATE TRIGGER nodes_parent_live_directory_on_insert
BEFORE INSERT ON nodes
WHEN NEW.parent_id IS NOT NULL AND NEW.deleted_at_ms IS NULL
BEGIN
    SELECT RAISE(ABORT, 'namespace invariant: parent must be a live directory')
    WHERE NOT EXISTS (SELECT 1 FROM nodes
                      WHERE id = NEW.parent_id AND kind = 'directory' AND deleted_at_ms IS NULL);
END;

CREATE TRIGGER nodes_parent_live_directory_on_update
BEFORE UPDATE OF parent_id, deleted_at_ms ON nodes
WHEN NEW.parent_id IS NOT NULL AND NEW.deleted_at_ms IS NULL
BEGIN
    SELECT RAISE(ABORT, 'namespace invariant: parent must be a live directory')
    WHERE NOT EXISTS (SELECT 1 FROM nodes
                      WHERE id = NEW.parent_id AND kind = 'directory' AND deleted_at_ms IS NULL);
END;

CREATE TRIGGER nodes_root_immutable
BEFORE UPDATE OF parent_id, name, name_key, kind, deleted_at_ms ON nodes
WHEN OLD.parent_id IS NULL
BEGIN
    SELECT RAISE(ABORT, 'namespace invariant: the root directory cannot be changed');
END;

CREATE TRIGGER nodes_kind_immutable
BEFORE UPDATE OF kind ON nodes
WHEN NEW.kind <> OLD.kind
BEGIN
    SELECT RAISE(ABORT, 'namespace invariant: node kind cannot change');
END;

CREATE TRIGGER nodes_no_hard_delete
BEFORE DELETE ON nodes
BEGIN
    SELECT RAISE(ABORT, 'namespace invariant: nodes are tombstoned, not deleted');
END;

CREATE TRIGGER nodes_tombstone_requires_no_live_children
BEFORE UPDATE OF deleted_at_ms ON nodes
WHEN NEW.deleted_at_ms IS NOT NULL AND OLD.deleted_at_ms IS NULL
BEGIN
    SELECT RAISE(ABORT, 'namespace invariant: directory has live children')
    WHERE EXISTS (SELECT 1 FROM nodes WHERE parent_id = OLD.id AND deleted_at_ms IS NULL);
END;

CREATE TRIGGER nodes_current_version_committed
BEFORE UPDATE OF current_version_id ON nodes
WHEN NEW.current_version_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'namespace invariant: current version must be committed for this node')
    WHERE NOT EXISTS (SELECT 1 FROM file_versions
                      WHERE id = NEW.current_version_id AND state = 'committed' AND node_id = NEW.id);
END;

CREATE TRIGGER file_versions_state_forward_only
BEFORE UPDATE OF state, node_id ON file_versions
WHEN OLD.state <> 'staged'
BEGIN
    SELECT RAISE(ABORT, 'namespace invariant: only staged versions change state');
END;
