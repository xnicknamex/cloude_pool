-- Provider credentials (M6-3, ADR 0014 section 4; ADR 0012 decision D3).
--
-- AES-256-GCM under a key derived from the data key, so a copy of this
-- database alone reveals none. The account and the generation are bound to
-- the ciphertext. Every replacement raises the generation; a writer that
-- read an older one is refused. A checkpoint carries the rows as they are.

CREATE TABLE account_secrets (
    account_id INTEGER PRIMARY KEY REFERENCES account_storage (account_id),
    key_id INTEGER NOT NULL CHECK (key_id >= 0),
    generation INTEGER NOT NULL CHECK (generation >= 1),
    nonce BLOB NOT NULL CHECK (length(nonce) = 12),
    -- Ciphertext, then the 16-byte tag.
    ciphertext BLOB NOT NULL CHECK (length(ciphertext) > 16),
    updated_at_ms INTEGER NOT NULL
);

CREATE TRIGGER account_secrets_generation_rises
BEFORE UPDATE ON account_secrets
WHEN NEW.account_id IS NOT OLD.account_id OR NEW.generation <= OLD.generation
BEGIN
    SELECT RAISE(ABORT, 'a credential is only replaced by a newer one of its account');
END;
