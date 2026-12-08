-- Data-key envelopes, backup configuration, checkpoints, and restores (M1b-5).
--
-- The keyring holds each data key only wrapped by the owner's recovery key
-- (the envelope). The usable key lives in the key file next to the
-- database, never in the database or in a backup.

CREATE TABLE keyring (
    key_id INTEGER PRIMARY KEY CHECK (key_id BETWEEN 1 AND 4294967295),
    -- Serialized envelope: the data key wrapped by the recovery key.
    envelope BLOB NOT NULL,
    -- Derived from the data key; identifies the matching key file.
    key_check BLOB NOT NULL CHECK (length(key_check) = 32),
    created_at_ms INTEGER NOT NULL
);

CREATE TRIGGER keyring_immutable
BEFORE UPDATE ON keyring
BEGIN
    SELECT RAISE(ABORT, 'key invariant: keyring entries are immutable');
END;

CREATE TRIGGER keyring_no_delete
BEFORE DELETE ON keyring
BEGIN
    SELECT RAISE(ABORT, 'key invariant: keyring entries are never deleted');
END;

-- What to back up where. No local directory and no accounts means backups
-- are off.
CREATE TABLE backup_settings (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    local_dir TEXT CHECK (local_dir IS NULL OR local_dir <> ''),
    keep_last INTEGER NOT NULL CHECK (keep_last BETWEEN 1 AND 1000)
);

INSERT INTO backup_settings (singleton, local_dir, keep_last) VALUES (1, NULL, 7);

CREATE TRIGGER backup_settings_no_delete
BEFORE DELETE ON backup_settings
BEGIN
    SELECT RAISE(ABORT, 'backup invariant: settings row is permanent');
END;

-- Accounts chosen to receive a full copy of every checkpoint.
CREATE TABLE backup_accounts (
    account_id INTEGER PRIMARY KEY REFERENCES accounts (id)
);

-- One metadata checkpoint. The row is written before the snapshot, so the
-- snapshot itself records its own sequence number.
CREATE TABLE checkpoints (
    seq INTEGER PRIMARY KEY CHECK (seq >= 1),
    key_id INTEGER NOT NULL REFERENCES keyring (key_id),
    salt BLOB NOT NULL CHECK (length(salt) = 32),
    state TEXT NOT NULL CHECK (state IN ('writing', 'complete', 'failed', 'retired')),
    plaintext_len INTEGER CHECK (plaintext_len > 0),
    stripe_count INTEGER CHECK (stripe_count > 0),
    created_at_ms INTEGER NOT NULL,
    CHECK ((plaintext_len IS NULL) = (stripe_count IS NULL)),
    CHECK (state IN ('writing', 'failed') OR plaintext_len IS NOT NULL)
);

-- One destination of one checkpoint: an account or a local directory.
-- 'planned' copies may exist partially; only named objects are deleted.
CREATE TABLE checkpoint_copies (
    id INTEGER PRIMARY KEY,
    seq INTEGER NOT NULL REFERENCES checkpoints (seq),
    account_id INTEGER REFERENCES accounts (id),
    local_dir TEXT,
    state TEXT NOT NULL CHECK (state IN ('planned', 'stored', 'absent')),
    CHECK ((account_id IS NULL) <> (local_dir IS NULL))
);

CREATE INDEX checkpoint_copies_seq ON checkpoint_copies (seq);

CREATE TRIGGER checkpoint_copies_forward_only
BEFORE UPDATE ON checkpoint_copies
BEGIN
    SELECT RAISE(ABORT, 'backup invariant: copy identity is immutable')
    WHERE NEW.seq IS NOT OLD.seq OR NEW.account_id IS NOT OLD.account_id
       OR NEW.local_dir IS NOT OLD.local_dir;
    SELECT RAISE(ABORT, 'backup invariant: copy state moves forward only')
    WHERE NOT (NEW.state = OLD.state
               OR (OLD.state = 'planned' AND NEW.state IN ('stored', 'absent'))
               OR (OLD.state = 'stored' AND NEW.state = 'absent'));
END;

-- Each restore into this database. Later work (M2) binds sessions and
-- device credentials to the latest restore, so a restored database never
-- revives credentials.
CREATE TABLE restores (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    restored_at_ms INTEGER NOT NULL,
    checkpoint_seq INTEGER NOT NULL,
    -- Highest checkpoint seen at the sources; new checkpoints number above it.
    highest_seen_seq INTEGER NOT NULL CHECK (highest_seen_seq >= checkpoint_seq)
);

CREATE TRIGGER restores_no_delete
BEFORE DELETE ON restores
BEGIN
    SELECT RAISE(ABORT, 'backup invariant: restore records are permanent');
END;
