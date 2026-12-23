-- Background verification (M6-4, ADR 0014 section 5).
--
-- When a stored shard was last read whole and matched its MAC, and what the
-- last check that could reach it found wrong. Neither changes the shard's
-- state: a damaged one stays recorded until a repair replaces it. A check
-- that could not reach the account changes nothing here. 'lost' is for
-- accounts the owner declares lost (M6-5); no check sets it.

ALTER TABLE shard_objects ADD COLUMN verified_at_ms INTEGER;
ALTER TABLE shard_objects ADD COLUMN damage TEXT CHECK (damage IN ('missing', 'invalid', 'lost'));

CREATE INDEX shard_objects_scrub ON shard_objects (COALESCE(verified_at_ms, 0))
    WHERE state = 'stored' AND retiring = 0;
CREATE INDEX shard_objects_damaged ON shard_objects (version_id, host_id)
    WHERE damage IS NOT NULL;

-- The owner's upkeep settings; the defaults are decisions of issue #32.
CREATE TABLE upkeep_settings (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    -- Every shard is verified about once in this many days.
    scrub_days INTEGER NOT NULL DEFAULT 30 CHECK (scrub_days BETWEEN 1 AND 365)
);
INSERT INTO upkeep_settings (singleton) VALUES (1);
CREATE TRIGGER upkeep_settings_no_delete
BEFORE DELETE ON upkeep_settings
BEGIN
    SELECT RAISE(ABORT, 'upkeep settings are never deleted');
END;
