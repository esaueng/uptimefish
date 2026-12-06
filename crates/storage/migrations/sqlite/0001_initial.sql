-- Initial schema, SQLite flavour. Keep it in step with ../postgres.
--
-- Times are integer milliseconds since the Unix epoch, UTC. Ids are 64-bit
-- integers; AUTOINCREMENT stops SQLite reusing the id of a deleted row.
-- JSON columns hold serde JSON as TEXT.

-- Everything a customer owns hangs off an account. Self-hosted installs have one.
CREATE TABLE accounts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    -- The email lowercased by the storage crate, so uniqueness ignores case
    -- the same way in both backends.
    email_key TEXT NOT NULL UNIQUE,
    -- An opaque PHC string. The API crate hashes and verifies passwords.
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'viewer')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX users_account ON users (account_id);

-- Only the SHA-256 of a session token is stored.
CREATE TABLE sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash BLOB NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX sessions_user ON sessions (user_id);
CREATE INDEX sessions_expires ON sessions (expires_at);

CREATE TABLE api_tokens (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    token_hash BLOB NOT NULL UNIQUE,
    read_only BOOLEAN NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    expires_at INTEGER
);
CREATE INDEX api_tokens_account ON api_tokens (account_id);
CREATE INDEX api_tokens_user ON api_tokens (user_id);

CREATE TABLE monitors (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    -- core::Check as JSON, so new check types need no schema change.
    check_config TEXT NOT NULL,
    interval_secs INTEGER NOT NULL,
    timeout_ms INTEGER NOT NULL,
    failure_threshold INTEGER NOT NULL,
    paused BOOLEAN NOT NULL,
    -- SHA-256 of a heartbeat monitor's ping token.
    ping_token_hash BLOB UNIQUE,
    last_ping_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX monitors_account ON monitors (account_id);

-- Raw results. Pruned sooner than the hourly rollups below.
CREATE TABLE check_results (
    id INTEGER PRIMARY KEY,
    monitor_id INTEGER NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    location_id INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    elapsed_ms INTEGER NOT NULL,
    up BOOLEAN NOT NULL,
    -- The final HTTP status of an up result, when there is one.
    status_code INTEGER,
    -- core::Failure as JSON for a down result.
    failure TEXT,
    -- Whole days left on a verified TLS leaf certificate, when checked.
    tls_days_remaining INTEGER
);
CREATE INDEX check_results_monitor_time ON check_results (monitor_id, started_at);
CREATE INDEX check_results_time ON check_results (started_at);

-- One row per monitor per UTC hour, updated with every result. Latency
-- figures cover up results only.
-- One row: the highest cutoff prune_results has applied. Raw results
-- before it may be gone, so aggregates read those hours from rollups.
CREATE TABLE raw_retention (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    pruned_before INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE check_rollups (
    monitor_id INTEGER NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    hour_start INTEGER NOT NULL,
    checks INTEGER NOT NULL,
    up INTEGER NOT NULL,
    latency_sum_ms INTEGER NOT NULL,
    latency_max_ms INTEGER,
    PRIMARY KEY (monitor_id, hour_start)
) WITHOUT ROWID;
CREATE INDEX check_rollups_hour ON check_rollups (hour_start);

-- core::MonitorState as JSON.
CREATE TABLE monitor_states (
    monitor_id INTEGER PRIMARY KEY REFERENCES monitors (id) ON DELETE CASCADE,
    state TEXT NOT NULL
);

CREATE TABLE incidents (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    monitor_id INTEGER NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    resolved_at INTEGER,
    -- core::Failure as JSON.
    cause TEXT NOT NULL,
    CHECK (resolved_at IS NULL OR resolved_at >= started_at)
);
-- At most one open incident per monitor.
CREATE UNIQUE INDEX incidents_one_open ON incidents (monitor_id) WHERE resolved_at IS NULL;
CREATE INDEX incidents_monitor_started ON incidents (monitor_id, started_at);

-- Updates shown on status pages.
CREATE TABLE incident_notes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    incident_id INTEGER NOT NULL REFERENCES incidents (id) ON DELETE CASCADE,
    at INTEGER NOT NULL,
    body TEXT NOT NULL
);
CREATE INDEX incident_notes_incident ON incident_notes (incident_id, at);

CREATE TABLE channels (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    -- JSON settings, including secrets such as webhook URLs and API keys.
    config TEXT NOT NULL,
    enabled BOOLEAN NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX channels_account ON channels (account_id);

CREATE TABLE monitor_channels (
    monitor_id INTEGER NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    channel_id INTEGER NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    PRIMARY KEY (monitor_id, channel_id)
) WITHOUT ROWID;
CREATE INDEX monitor_channels_channel ON monitor_channels (channel_id);

-- Every alert sent or attempted. The account and channel kind are copied in,
-- so deleting a channel does not reset the monthly email count.
CREATE TABLE deliveries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    channel_id INTEGER REFERENCES channels (id) ON DELETE SET NULL,
    incident_id INTEGER REFERENCES incidents (id) ON DELETE SET NULL,
    channel_kind TEXT NOT NULL,
    event TEXT NOT NULL,
    at INTEGER NOT NULL,
    ok BOOLEAN NOT NULL,
    error_code TEXT
);
CREATE INDEX deliveries_account_at ON deliveries (account_id, at);
CREATE INDEX deliveries_account_kind_at ON deliveries (account_id, channel_kind, at);
CREATE INDEX deliveries_channel ON deliveries (channel_id);
CREATE INDEX deliveries_incident ON deliveries (incident_id);

CREATE TABLE status_pages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    slug TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    published BOOLEAN NOT NULL,
    custom_hostname TEXT UNIQUE,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX status_pages_account ON status_pages (account_id);

CREATE TABLE status_page_monitors (
    page_id INTEGER NOT NULL REFERENCES status_pages (id) ON DELETE CASCADE,
    monitor_id INTEGER NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    display_name TEXT,
    PRIMARY KEY (page_id, monitor_id)
) WITHOUT ROWID;
CREATE INDEX status_page_monitors_monitor ON status_page_monitors (monitor_id);

CREATE TABLE settings (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (account_id, key)
) WITHOUT ROWID;
