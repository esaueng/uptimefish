-- Initial schema, Postgres flavour. Keep it in step with ../sqlite.
--
-- Times are BIGINT milliseconds since the Unix epoch, UTC. Ids are BIGINT
-- identities. JSON columns are JSONB.

-- Everything a customer owns hangs off an account. Self-hosted installs have one.
CREATE TABLE accounts (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name TEXT NOT NULL,
    created_at BIGINT NOT NULL
);

CREATE TABLE users (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    -- The email lowercased by the storage crate, so uniqueness ignores case
    -- the same way in both backends.
    email_key TEXT NOT NULL UNIQUE,
    -- An opaque PHC string. The API crate hashes and verifies passwords.
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'viewer')),
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX users_account ON users (account_id);

-- Only the SHA-256 of a session token is stored.
CREATE TABLE sessions (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash BYTEA NOT NULL UNIQUE,
    created_at BIGINT NOT NULL,
    last_seen_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL
);
CREATE INDEX sessions_user ON sessions (user_id);
CREATE INDEX sessions_expires ON sessions (expires_at);

CREATE TABLE api_tokens (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    user_id BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    token_hash BYTEA NOT NULL UNIQUE,
    read_only BOOLEAN NOT NULL,
    created_at BIGINT NOT NULL,
    last_used_at BIGINT,
    expires_at BIGINT
);
CREATE INDEX api_tokens_account ON api_tokens (account_id);
CREATE INDEX api_tokens_user ON api_tokens (user_id);

CREATE TABLE monitors (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    -- core::Check as JSON, so new check types need no schema change.
    check_config JSONB NOT NULL,
    interval_secs BIGINT NOT NULL,
    timeout_ms BIGINT NOT NULL,
    failure_threshold BIGINT NOT NULL,
    paused BOOLEAN NOT NULL,
    -- SHA-256 of a heartbeat monitor's ping token.
    ping_token_hash BYTEA UNIQUE,
    last_ping_at BIGINT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX monitors_account ON monitors (account_id);

-- Raw results. Pruned sooner than the hourly rollups below.
CREATE TABLE check_results (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    monitor_id BIGINT NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    location_id BIGINT NOT NULL,
    started_at BIGINT NOT NULL,
    elapsed_ms BIGINT NOT NULL,
    up BOOLEAN NOT NULL,
    -- The final HTTP status of an up result, when there is one.
    status_code BIGINT,
    -- core::Failure as JSON for a down result.
    failure JSONB,
    -- Whole days left on a verified TLS leaf certificate, when checked.
    tls_days_remaining BIGINT
);
CREATE INDEX check_results_monitor_time ON check_results (monitor_id, started_at);
CREATE INDEX check_results_time ON check_results (started_at);

-- One row per monitor per UTC hour, updated with every result. Latency
-- figures cover up results only.
-- One row: the highest cutoff prune_results has applied. Raw results
-- before it may be gone, so aggregates read those hours from rollups.
CREATE TABLE raw_retention (
    id BIGINT PRIMARY KEY CHECK (id = 1),
    pruned_before BIGINT NOT NULL
);

CREATE TABLE check_rollups (
    monitor_id BIGINT NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    hour_start BIGINT NOT NULL,
    checks BIGINT NOT NULL,
    up BIGINT NOT NULL,
    latency_sum_ms BIGINT NOT NULL,
    latency_max_ms BIGINT,
    PRIMARY KEY (monitor_id, hour_start)
);
CREATE INDEX check_rollups_hour ON check_rollups (hour_start);

-- core::MonitorState as JSON.
CREATE TABLE monitor_states (
    monitor_id BIGINT PRIMARY KEY REFERENCES monitors (id) ON DELETE CASCADE,
    state JSONB NOT NULL
);

CREATE TABLE incidents (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    monitor_id BIGINT NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    started_at BIGINT NOT NULL,
    resolved_at BIGINT,
    -- core::Failure as JSON.
    cause JSONB NOT NULL,
    CHECK (resolved_at IS NULL OR resolved_at >= started_at)
);
-- At most one open incident per monitor.
CREATE UNIQUE INDEX incidents_one_open ON incidents (monitor_id) WHERE resolved_at IS NULL;
CREATE INDEX incidents_monitor_started ON incidents (monitor_id, started_at);

-- Updates shown on status pages.
CREATE TABLE incident_notes (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    incident_id BIGINT NOT NULL REFERENCES incidents (id) ON DELETE CASCADE,
    at BIGINT NOT NULL,
    body TEXT NOT NULL
);
CREATE INDEX incident_notes_incident ON incident_notes (incident_id, at);

CREATE TABLE channels (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    -- JSON settings, including secrets such as webhook URLs and API keys.
    config JSONB NOT NULL,
    enabled BOOLEAN NOT NULL,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX channels_account ON channels (account_id);

CREATE TABLE monitor_channels (
    monitor_id BIGINT NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    channel_id BIGINT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    PRIMARY KEY (monitor_id, channel_id)
);
CREATE INDEX monitor_channels_channel ON monitor_channels (channel_id);

-- Every alert sent or attempted. The account and channel kind are copied in,
-- so deleting a channel does not reset the monthly email count.
CREATE TABLE deliveries (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    channel_id BIGINT REFERENCES channels (id) ON DELETE SET NULL,
    incident_id BIGINT REFERENCES incidents (id) ON DELETE SET NULL,
    channel_kind TEXT NOT NULL,
    event TEXT NOT NULL,
    at BIGINT NOT NULL,
    ok BOOLEAN NOT NULL,
    error_code TEXT
);
CREATE INDEX deliveries_account_at ON deliveries (account_id, at);
CREATE INDEX deliveries_account_kind_at ON deliveries (account_id, channel_kind, at);
CREATE INDEX deliveries_channel ON deliveries (channel_id);
CREATE INDEX deliveries_incident ON deliveries (incident_id);

CREATE TABLE status_pages (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    slug TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    published BOOLEAN NOT NULL,
    custom_hostname TEXT UNIQUE,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX status_pages_account ON status_pages (account_id);

CREATE TABLE status_page_monitors (
    page_id BIGINT NOT NULL REFERENCES status_pages (id) ON DELETE CASCADE,
    monitor_id BIGINT NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    position BIGINT NOT NULL,
    display_name TEXT,
    PRIMARY KEY (page_id, monitor_id)
);
CREATE INDEX status_page_monitors_monitor ON status_page_monitors (monitor_id);

CREATE TABLE settings (
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value JSONB NOT NULL,
    PRIMARY KEY (account_id, key)
);
