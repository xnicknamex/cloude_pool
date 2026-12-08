-- Owner login, browser sessions, and per-device mount credentials (M2-1).
--
-- Only verifiers are stored: an Argon2id hash of the owner password, and
-- SHA-256/HMAC verifiers of high-entropy session tokens and device
-- secrets. Validity is decided here, in transactional metadata, never by
-- mutable flags held in memory.

CREATE TABLE owner (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    username TEXT NOT NULL CHECK (length(username) BETWEEN 1 AND 64),
    -- PHC string: $argon2id$v=19$m=...,t=...,p=...$salt$hash
    password_hash TEXT NOT NULL CHECK (password_hash LIKE '$argon2id$%'),
    created_at_ms INTEGER NOT NULL,
    password_changed_at_ms INTEGER NOT NULL
);

CREATE TRIGGER owner_no_delete
BEFORE DELETE ON owner
BEGIN
    SELECT RAISE(ABORT, 'auth invariant: the owner is never deleted');
END;

CREATE TABLE sessions (
    id INTEGER PRIMARY KEY,
    -- SHA-256 of the 32-byte random token; the token itself is never stored.
    token_hash BLOB NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    created_at_ms INTEGER NOT NULL,
    last_seen_at_ms INTEGER NOT NULL,
    absolute_expiry_ms INTEGER NOT NULL CHECK (absolute_expiry_ms > created_at_ms),
    revoked_at_ms INTEGER,
    revoked_reason TEXT CHECK (revoked_reason IN
        ('logout', 'revoked', 'password-reset', 'restore', 'limit')),
    CHECK ((revoked_at_ms IS NULL) = (revoked_reason IS NULL))
);

CREATE TABLE devices (
    -- Public credential id, part of the app password.
    id INTEGER PRIMARY KEY,
    label TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 64),
    capability TEXT NOT NULL CHECK (capability IN ('read-only', 'read-write')),
    -- HMAC-SHA256 keyed by the 32-byte secret; the secret is never stored.
    verifier BLOB NOT NULL CHECK (length(verifier) = 32),
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER CHECK (expires_at_ms IS NULL OR expires_at_ms > created_at_ms),
    last_used_at_ms INTEGER,
    revoked_at_ms INTEGER,
    revoked_reason TEXT CHECK (revoked_reason IN
        ('revoked', 'password-reset', 'restore')),
    CHECK ((revoked_at_ms IS NULL) = (revoked_reason IS NULL))
);

-- Device ids are part of app passwords and are never reused.
CREATE TRIGGER devices_no_delete
BEFORE DELETE ON devices
BEGIN
    SELECT RAISE(ABORT, 'auth invariant: device credentials are revoked, never deleted');
END;

-- Revocation is final, and nothing about a credential's grant changes.
CREATE TRIGGER sessions_revocation_final
BEFORE UPDATE ON sessions
BEGIN
    SELECT RAISE(ABORT, 'auth invariant: session identity is immutable')
    WHERE NEW.token_hash IS NOT OLD.token_hash
       OR NEW.created_at_ms IS NOT OLD.created_at_ms
       OR NEW.absolute_expiry_ms IS NOT OLD.absolute_expiry_ms;
    SELECT RAISE(ABORT, 'auth invariant: revocation is final')
    WHERE OLD.revoked_at_ms IS NOT NULL
      AND (NEW.revoked_at_ms IS NOT OLD.revoked_at_ms
           OR NEW.revoked_reason IS NOT OLD.revoked_reason);
END;

CREATE TRIGGER devices_revocation_final
BEFORE UPDATE ON devices
BEGIN
    SELECT RAISE(ABORT, 'auth invariant: device grant is immutable')
    WHERE NEW.capability IS NOT OLD.capability
       OR NEW.verifier IS NOT OLD.verifier
       OR NEW.created_at_ms IS NOT OLD.created_at_ms
       OR NEW.expires_at_ms IS NOT OLD.expires_at_ms;
    SELECT RAISE(ABORT, 'auth invariant: revocation is final')
    WHERE OLD.revoked_at_ms IS NOT NULL
      AND (NEW.revoked_at_ms IS NOT OLD.revoked_at_ms
           OR NEW.revoked_reason IS NOT OLD.revoked_reason);
END;

-- A restored database starts a new authentication epoch: every session and
-- device credential it contains is revoked in the transaction that records
-- the restore, so a backup can never revive a revoked or stolen credential.
CREATE TRIGGER restores_revoke_credentials
AFTER INSERT ON restores
BEGIN
    UPDATE sessions SET revoked_at_ms = NEW.restored_at_ms, revoked_reason = 'restore'
    WHERE revoked_at_ms IS NULL;
    UPDATE devices SET revoked_at_ms = NEW.restored_at_ms, revoked_reason = 'restore'
    WHERE revoked_at_ms IS NULL;
END;
