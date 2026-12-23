-- Incidents and the audit log (M6-7, ADR 0014 section 8).

-- An outage this long is shown as an alert.
ALTER TABLE upkeep_settings ADD COLUMN outage_alert_hours INTEGER NOT NULL DEFAULT 24
    CHECK (outage_alert_hours BETWEEN 1 AND 720);

-- Outages of an account, or of all accounts of a host at once
-- (`account_id` NULL). A record for the owner: nothing acts on it.
CREATE TABLE incidents (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host_id INTEGER NOT NULL REFERENCES hosts (id),
    account_id INTEGER REFERENCES accounts (id),
    problem TEXT NOT NULL,
    first_at_ms INTEGER NOT NULL,
    -- Start of the present or latest outage; there were `occurrences`.
    since_ms INTEGER NOT NULL,
    occurrences INTEGER NOT NULL DEFAULT 1 CHECK (occurrences >= 1),
    last_at_ms INTEGER NOT NULL,
    next_try_at_ms INTEGER,
    alerted_at_ms INTEGER,
    ended_at_ms INTEGER
);
CREATE UNIQUE INDEX incidents_open ON incidents (host_id, COALESCE(account_id, 0))
    WHERE ended_at_ms IS NULL;

-- What the owner, or a command on the server, changed. Written by triggers
-- where a row change is the event, so in the same transaction. Every entry
-- names its columns: no password, token, verifier, credential, or setting
-- value is ever copied here.
CREATE TABLE audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at_ms INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER)),
    action TEXT NOT NULL,
    subject TEXT NOT NULL
);
CREATE TRIGGER audit_log_no_update
BEFORE UPDATE ON audit_log
BEGIN
    SELECT RAISE(ABORT, 'audit entries never change');
END;
CREATE TRIGGER audit_log_bounded
AFTER INSERT ON audit_log
BEGIN
    DELETE FROM audit_log WHERE id <= NEW.id - 10000;
END;

CREATE TRIGGER audit_owner_created AFTER INSERT ON owner
BEGIN
    INSERT INTO audit_log (action, subject) VALUES ('owner created', NEW.username);
END;
CREATE TRIGGER audit_password_reset AFTER UPDATE OF password_hash ON owner
BEGIN
    INSERT INTO audit_log (action, subject) VALUES ('password reset', NEW.username);
END;
CREATE TRIGGER audit_session_started AFTER INSERT ON sessions
BEGIN
    INSERT INTO audit_log (action, subject) VALUES ('signed in', 'session ' || NEW.id);
END;
CREATE TRIGGER audit_session_ended AFTER UPDATE OF revoked_at_ms ON sessions
WHEN OLD.revoked_at_ms IS NULL AND NEW.revoked_at_ms IS NOT NULL
BEGIN
    INSERT INTO audit_log (action, subject)
    VALUES ('session ended', 'session ' || NEW.id || ' (' || NEW.revoked_reason || ')');
END;
CREATE TRIGGER audit_device_created AFTER INSERT ON devices
BEGIN
    INSERT INTO audit_log (action, subject)
    VALUES ('device added', 'device ' || NEW.id || ', ' || NEW.label || ' (' || NEW.capability || ')');
END;
CREATE TRIGGER audit_device_revoked AFTER UPDATE OF revoked_at_ms ON devices
WHEN OLD.revoked_at_ms IS NULL AND NEW.revoked_at_ms IS NOT NULL
BEGIN
    INSERT INTO audit_log (action, subject)
    VALUES ('device revoked', 'device ' || NEW.id || ', ' || NEW.label || ' (' || NEW.revoked_reason || ')');
END;
CREATE TRIGGER audit_host_created AFTER INSERT ON hosts
BEGIN
    INSERT INTO audit_log (action, subject) VALUES ('host added', NEW.label);
END;
CREATE TRIGGER audit_account_created AFTER INSERT ON accounts
BEGIN
    INSERT INTO audit_log (action, subject)
    SELECT 'account added', label || ' / ' || NEW.label || ' (' || NEW.backend || ')'
    FROM hosts WHERE id = NEW.host_id;
END;
CREATE TRIGGER audit_account_lifecycle AFTER UPDATE OF lifecycle ON accounts
WHEN NEW.lifecycle <> OLD.lifecycle
BEGIN
    INSERT INTO audit_log (action, subject)
    SELECT CASE NEW.lifecycle
             WHEN 'draining' THEN 'drain started'
             WHEN 'declared_lost' THEN 'account declared lost'
             WHEN 'disabled' THEN 'account disabled'
             WHEN 'removed' THEN 'account removed'
             ELSE CASE OLD.lifecycle
                    WHEN 'draining' THEN 'drain ended'
                    WHEN 'declared_lost' THEN 'lost account taken back'
                    ELSE 'account enabled' END
           END, label || ' / ' || NEW.label
    FROM hosts WHERE id = NEW.host_id;
END;
CREATE TRIGGER audit_drain_paused AFTER UPDATE OF paused ON account_leaving
WHEN NEW.paused <> OLD.paused AND NEW.reason = 'drain'
BEGIN
    INSERT INTO audit_log (action, subject)
    SELECT CASE NEW.paused WHEN 1 THEN 'drain paused' ELSE 'drain resumed' END,
           h.label || ' / ' || a.label
    FROM accounts a JOIN hosts h ON h.id = a.host_id WHERE a.id = NEW.account_id;
END;
CREATE TRIGGER audit_localdisk_settings
AFTER UPDATE OF localdisk_quota_bytes, localdisk_max_objects, localdisk_max_object_bytes ON accounts
BEGIN
    INSERT INTO audit_log (action, subject)
    SELECT 'account settings changed', label || ' / ' || NEW.label FROM hosts WHERE id = NEW.host_id;
END;
CREATE TRIGGER audit_plugin_settings AFTER UPDATE OF settings ON account_settings
BEGIN
    INSERT INTO audit_log (action, subject)
    SELECT 'account settings changed', h.label || ' / ' || a.label
    FROM accounts a JOIN hosts h ON h.id = a.host_id WHERE a.id = NEW.account_id;
END;
CREATE TRIGGER audit_upkeep_settings
AFTER UPDATE OF scrub_days, grace_days, outage_alert_hours ON upkeep_settings
WHEN (NEW.scrub_days, NEW.grace_days, NEW.outage_alert_hours)
     IS NOT (OLD.scrub_days, OLD.grace_days, OLD.outage_alert_hours)
BEGIN
    INSERT INTO audit_log (action, subject)
    VALUES ('upkeep settings changed', 'verification ' || NEW.scrub_days || ' days, deletion after '
            || NEW.grace_days || ' days, outage alert after ' || NEW.outage_alert_hours || ' hours');
END;
CREATE TRIGGER audit_reclamation_allowed AFTER UPDATE OF reclaim_after_restore ON upkeep_settings
WHEN NEW.reclaim_after_restore <> OLD.reclaim_after_restore
BEGIN
    INSERT INTO audit_log (action, subject)
    VALUES ('deletions allowed after a restore', 'restore ' || NEW.reclaim_after_restore);
END;
CREATE TRIGGER audit_restored AFTER INSERT ON restores
BEGIN
    INSERT INTO audit_log (action, subject)
    VALUES ('backup restored', 'checkpoint ' || NEW.checkpoint_seq);
END;
