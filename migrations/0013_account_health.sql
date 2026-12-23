-- Observed health of accounts (M6-1, ADR 0014 section 2).
--
-- Observations only: they never change lifecycle, copies, or targets, and
-- say nothing about whether an object exists. Authentication, reachability,
-- and a full account are separate columns because they can coexist. An
-- account without a row has never had a problem. Kept so that a restart
-- does not forget an outage or its backoff; a restore clears it.

CREATE TABLE account_health (
    account_id INTEGER PRIMARY KEY REFERENCES accounts (id),
    auth TEXT NOT NULL CHECK (auth IN ('valid', 'expired', 'blocked')),
    reach TEXT NOT NULL CHECK (reach IN ('healthy', 'suspect', 'rate_limited', 'unavailable')),
    is_full INTEGER NOT NULL CHECK (is_full IN (0, 1)),
    -- Failures since the last successful transfer; the backoff follows it.
    failures INTEGER NOT NULL CHECK (failures >= 0),
    -- When the account is probed again; NULL while it is usable, or
    -- blocked until the owner acts.
    next_probe_at_ms INTEGER,
    -- Start of the current outage; NULL while the account is usable.
    out_since_ms INTEGER,
    last_ok_at_ms INTEGER,
    last_failure_at_ms INTEGER,
    -- The normalized backend error; it holds no secret (ADR 0012 section 6).
    last_error TEXT NOT NULL DEFAULT ''
);
