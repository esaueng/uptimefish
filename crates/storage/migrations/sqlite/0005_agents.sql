-- Push agents, SQLite flavour. Keep it in step with ../postgres.
--
-- An agent is a small program a customer runs inside their own network. It
-- fetches the monitors assigned to it and pushes their results out over
-- HTTPS. Every agent is a check location: its id is the location id its
-- results carry in check_results.location_id.
--
-- Node location ids come from configuration and must be below 2^32; agent
-- ids start at 2^32 (core::AGENT_LOCATION_MIN), so the two never collide.
-- The CHECK enforces it, and the sqlite_sequence row below makes
-- AUTOINCREMENT hand out 2^32 first.
CREATE TABLE agents (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id >= 4294967296),
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    -- The last authenticated call from the agent.
    last_seen_at INTEGER,
    -- Set by the engine when it marks the agent offline, cleared when it
    -- comes back, so each change is acted on once.
    offline_since INTEGER
);
CREATE INDEX agents_account ON agents (account_id);
INSERT INTO sqlite_sequence (name, seq) VALUES ('agents', 4294967295);

-- Only the SHA-256 of an agent token is stored. An agent has at most two
-- tokens that are not revoked, so one can replace the other.
CREATE TABLE agent_tokens (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    agent_id INTEGER NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
    token_hash BLOB NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    revoked_at INTEGER
);
CREATE INDEX agent_tokens_agent ON agent_tokens (agent_id);

-- Batch ids an agent has sent recently, so a batch sent again is not
-- counted twice. Pruned after a day.
CREATE TABLE agent_batches (
    agent_id INTEGER NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
    batch_id TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    PRIMARY KEY (agent_id, batch_id)
) WITHOUT ROWID;
CREATE INDEX agent_batches_received ON agent_batches (received_at);

-- Where a monitor runs: NULL for the server's own nodes, as before, or the
-- agent it is assigned to. An agent cannot be deleted while a monitor
-- runs from it.
ALTER TABLE monitors ADD COLUMN location_id INTEGER REFERENCES agents (id);
CREATE INDEX monitors_location ON monitors (location_id);

-- An agent may send a batch again when the server could not confirm it,
-- so storage keeps one copy of each agent result: the insert skips a
-- result with the same monitor, agent and start. Node results (location
-- ids below 2^32) are left out, so nothing about them changes.
CREATE UNIQUE INDEX check_results_agent_once
    ON check_results (monitor_id, location_id, started_at)
    WHERE location_id >= 4294967296;
