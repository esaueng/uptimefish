-- Push agents, Postgres flavour. Keep it in step with ../sqlite.
--
-- An agent is a small program a customer runs inside their own network. It
-- fetches the monitors assigned to it and pushes their results out over
-- HTTPS. Every agent is a check location: its id is the location id its
-- results carry in check_results.location_id.
--
-- Node location ids come from configuration and must be below 2^32; agent
-- ids start at 2^32 (core::AGENT_LOCATION_MIN), so the two never collide.
-- The identity starts there and the CHECK enforces it.
CREATE TABLE agents (
    id BIGINT GENERATED ALWAYS AS IDENTITY (START WITH 4294967296 MINVALUE 4294967296)
        PRIMARY KEY CHECK (id >= 4294967296),
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    -- The last authenticated call from the agent.
    last_seen_at BIGINT,
    -- Set by the engine when it marks the agent offline, cleared when it
    -- comes back, so each change is acted on once.
    offline_since BIGINT
);
CREATE INDEX agents_account ON agents (account_id);

-- Only the SHA-256 of an agent token is stored. An agent has at most two
-- tokens that are not revoked, so one can replace the other.
CREATE TABLE agent_tokens (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    agent_id BIGINT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
    token_hash BYTEA NOT NULL UNIQUE,
    created_at BIGINT NOT NULL,
    last_used_at BIGINT,
    revoked_at BIGINT
);
CREATE INDEX agent_tokens_agent ON agent_tokens (agent_id);

-- Batch ids an agent has sent recently, so a batch sent again is not
-- counted twice. Pruned after a day.
CREATE TABLE agent_batches (
    agent_id BIGINT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
    batch_id TEXT NOT NULL,
    received_at BIGINT NOT NULL,
    PRIMARY KEY (agent_id, batch_id)
);
CREATE INDEX agent_batches_received ON agent_batches (received_at);

-- Where a monitor runs: NULL for the server's own nodes, as before, or the
-- agent it is assigned to. An agent cannot be deleted while a monitor
-- runs from it.
ALTER TABLE monitors ADD COLUMN location_id BIGINT REFERENCES agents (id);
CREATE INDEX monitors_location ON monitors (location_id);

-- An agent may send a batch again when the server could not confirm it,
-- so storage keeps one copy of each agent result: the insert skips a
-- result with the same monitor, agent and start. Node results (location
-- ids below 2^32) are left out, so nothing about them changes.
CREATE UNIQUE INDEX check_results_agent_once
    ON check_results (monitor_id, location_id, started_at)
    WHERE location_id >= 4294967296;
