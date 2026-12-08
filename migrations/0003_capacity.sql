-- Account capacity observations and durable capacity reservations (M1b-3).
--
-- An observation is the latest reported usage and limits of an account. A
-- limit is stored as a kind plus an optional value: 'unknown' is never
-- treated as unlimited. Reservations hold space for a staged version's
-- planned shards until its uploads settle or the version is released.

CREATE TABLE account_capacity (
    account_id INTEGER PRIMARY KEY REFERENCES accounts (id),
    observed_at_ms INTEGER NOT NULL,
    bytes_used INTEGER NOT NULL CHECK (bytes_used >= 0),
    bytes_limit_kind TEXT NOT NULL CHECK (bytes_limit_kind IN ('unknown', 'finite', 'unlimited')),
    bytes_limit INTEGER CHECK (bytes_limit >= 0),
    objects_used INTEGER NOT NULL CHECK (objects_used >= 0),
    objects_limit_kind TEXT NOT NULL CHECK (objects_limit_kind IN ('unknown', 'finite', 'unlimited')),
    objects_limit INTEGER CHECK (objects_limit >= 0),
    max_object_kind TEXT NOT NULL CHECK (max_object_kind IN ('unknown', 'finite', 'unlimited')),
    max_object_bytes INTEGER CHECK (max_object_bytes >= 0),
    CHECK ((bytes_limit_kind = 'finite') = (bytes_limit IS NOT NULL)),
    CHECK ((objects_limit_kind = 'finite') = (objects_limit IS NOT NULL)),
    CHECK ((max_object_kind = 'finite') = (max_object_bytes IS NOT NULL))
);

CREATE TABLE capacity_reservations (
    version_id INTEGER NOT NULL REFERENCES file_versions (id),
    account_id INTEGER NOT NULL REFERENCES accounts (id),
    bytes INTEGER NOT NULL CHECK (bytes >= 0),
    objects INTEGER NOT NULL CHECK (objects >= 0),
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (version_id, account_id)
);

CREATE INDEX capacity_reservations_account ON capacity_reservations (account_id);

-- Only a staged version can reserve space.
CREATE TRIGGER capacity_reservations_require_staged
BEFORE INSERT ON capacity_reservations
WHEN (SELECT state FROM file_versions WHERE id = NEW.version_id) IS NOT 'staged'
BEGIN
    SELECT RAISE(ABORT, 'capacity can only be reserved for a staged version');
END;
