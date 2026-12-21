-- Scheduled backups and the record of backup runs (M4-4).

-- Minutes between scheduled checkpoints; NULL means no schedule. A
-- schedule runs only while a destination is configured.
ALTER TABLE backup_settings ADD COLUMN schedule_minutes INTEGER DEFAULT 1440
    CHECK (schedule_minutes IS NULL OR schedule_minutes BETWEEN 15 AND 10080);

-- One backup run, manual or scheduled, with what failed and why. Only the
-- newest runs are kept.
CREATE TABLE backup_runs (
    id INTEGER PRIMARY KEY,
    trigger TEXT NOT NULL CHECK (trigger IN ('manual', 'scheduled')),
    started_at_ms INTEGER NOT NULL,
    seq INTEGER REFERENCES checkpoints (seq),
    outcome TEXT NOT NULL CHECK (outcome IN ('complete', 'partial', 'failed')),
    detail TEXT NOT NULL
);
