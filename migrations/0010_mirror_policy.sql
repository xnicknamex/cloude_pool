-- Mirror policy (M5-1, ADR 0013): per node and host an explicit include or
-- exclude; no row means inherit from the parent. The root's includes are
-- the pool's default targets. Policies name hosts, never plugins.
CREATE TABLE mirror_choices (
    node_id INTEGER NOT NULL REFERENCES nodes (id),
    host_id INTEGER NOT NULL REFERENCES hosts (id),
    choice  TEXT    NOT NULL CHECK (choice IN ('include', 'exclude')),
    PRIMARY KEY (node_id, host_id)
) WITHOUT ROWID;

CREATE INDEX mirror_choices_host ON mirror_choices (host_id);

-- Pool-wide mirror settings. `generation` rises with every policy change,
-- so work planned under an older policy can tell that it is stale.
CREATE TABLE mirror_settings (
    singleton            INTEGER PRIMARY KEY CHECK (singleton = 1),
    generation           INTEGER NOT NULL CHECK (generation >= 0),
    -- Complete mirrors that must survive before a removal retires copies
    -- (owner decision 2026-12-21: 2).
    min_complete_mirrors INTEGER NOT NULL CHECK (min_complete_mirrors BETWEEN 1 AND 16),
    -- Files mirrored at once by the job worker (owner decision: a setting).
    workers              INTEGER NOT NULL CHECK (workers BETWEEN 1 AND 16)
);

INSERT INTO mirror_settings (singleton, generation, min_complete_mirrors, workers)
VALUES (1, 0, 2, 2);

CREATE TRIGGER mirror_settings_no_delete
BEFORE DELETE ON mirror_settings
BEGIN
    SELECT RAISE(ABORT, 'mirror invariant: settings row is permanent');
END;

-- Until now every version went to every host: keep that as the root's
-- explicit targets.
INSERT INTO mirror_choices (node_id, host_id, choice)
SELECT n.id, h.id, 'include' FROM nodes n, hosts h WHERE n.parent_id IS NULL;
