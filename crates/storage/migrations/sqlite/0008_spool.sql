-- Replay receipts commit in the same transaction as the writes they guard.
CREATE TABLE spool_applied (
    key TEXT PRIMARY KEY NOT NULL,
    session TEXT NOT NULL,
    kind TEXT NOT NULL,
    target_id INTEGER,
    applied_at INTEGER NOT NULL
);
CREATE INDEX spool_applied_session ON spool_applied (session);

-- Replication and promotion preserve the database lineage.
INSERT INTO server_secrets (name, value) VALUES ('cluster_id', randomblob(16))
    ON CONFLICT (name) DO NOTHING;
