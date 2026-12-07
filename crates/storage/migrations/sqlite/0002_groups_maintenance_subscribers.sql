-- Monitor groups and tags, maintenance windows, status-page sections and
-- email subscribers, SQLite flavour. Keep it in step with ../postgres.

-- A monitor sits in at most one group. Names are unique per account,
-- ignoring case, through name_key (the lowercased name).
CREATE TABLE monitor_groups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    name_key TEXT NOT NULL,
    position INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX monitor_groups_account_name_key ON monitor_groups (account_id, name_key);

-- Deleting a group leaves its monitors ungrouped. Storage checks a group
-- belongs to the monitor's account before linking them.
ALTER TABLE monitors ADD COLUMN group_id INTEGER REFERENCES monitor_groups (id) ON DELETE SET NULL;
CREATE INDEX monitors_group ON monitors (group_id);

CREATE TABLE tags (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    name_key TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX tags_account_name_key ON tags (account_id, name_key);

CREATE TABLE monitor_tags (
    monitor_id INTEGER NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
    PRIMARY KEY (monitor_id, tag_id)
) WITHOUT ROWID;
CREATE INDEX monitor_tags_tag ON monitor_tags (tag_id);

-- Checks run during maintenance are kept, flagged, and left out of uptime:
-- the rollups count them in maintenance_checks instead of checks and up.
ALTER TABLE check_results ADD COLUMN maintenance BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE check_rollups ADD COLUMN maintenance_checks INTEGER NOT NULL DEFAULT 0;

CREATE TABLE maintenance_windows (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    starts_at INTEGER NOT NULL,
    ends_at INTEGER NOT NULL,
    -- Set once by the engine that emails subscribers about the start.
    start_notified BOOLEAN NOT NULL DEFAULT FALSE,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (ends_at > starts_at)
);
CREATE INDEX maintenance_windows_account ON maintenance_windows (account_id, starts_at);
CREATE INDEX maintenance_windows_ends ON maintenance_windows (ends_at);

CREATE TABLE maintenance_monitors (
    window_id INTEGER NOT NULL REFERENCES maintenance_windows (id) ON DELETE CASCADE,
    monitor_id INTEGER NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    PRIMARY KEY (window_id, monitor_id)
) WITHOUT ROWID;
CREATE INDEX maintenance_monitors_monitor ON maintenance_monitors (monitor_id);

-- Status pages: which bars to show, and whether visitors may subscribe.
-- Existing pages keep the 90-day bars and have no subscriptions.
ALTER TABLE status_pages ADD COLUMN bar_window TEXT NOT NULL DEFAULT '90d'
    CHECK (bar_window IN ('24h', '90d'));
ALTER TABLE status_pages ADD COLUMN subscriptions_enabled BOOLEAN NOT NULL DEFAULT FALSE;

-- Named, ordered groups of monitors on a page. An empty name shows no heading.
CREATE TABLE status_page_sections (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    page_id INTEGER NOT NULL REFERENCES status_pages (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    position INTEGER NOT NULL
);
CREATE INDEX status_page_sections_page ON status_page_sections (page_id, position);

-- Always set by storage; nullable only because SQLite cannot add a NOT NULL
-- column without a default.
ALTER TABLE status_page_monitors ADD COLUMN section_id INTEGER
    REFERENCES status_page_sections (id) ON DELETE CASCADE;
CREATE INDEX status_page_monitors_section ON status_page_monitors (section_id);

-- Every existing page gets one untitled section holding all its monitors.
INSERT INTO status_page_sections (page_id, name, position)
    SELECT id, '', 0 FROM status_pages;
UPDATE status_page_monitors SET section_id = (
    SELECT s.id FROM status_page_sections s WHERE s.page_id = status_page_monitors.page_id
);

-- Email subscribers of a status page. Active once confirmed_at is set.
CREATE TABLE status_page_subscribers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    page_id INTEGER NOT NULL REFERENCES status_pages (id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    -- The email lowercased, so one address subscribes once per page.
    email_key TEXT NOT NULL,
    -- Random bytes mixed into this subscriber's signed links.
    token_nonce BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    confirmation_sent_at INTEGER,
    confirmed_at INTEGER
);
CREATE UNIQUE INDEX status_page_subscribers_page_email_key
    ON status_page_subscribers (page_id, email_key);
CREATE INDEX status_page_subscribers_created ON status_page_subscribers (created_at);

-- Installation-wide secrets made on first use, such as the key that signs
-- subscriber links.
CREATE TABLE server_secrets (
    name TEXT PRIMARY KEY,
    value BLOB NOT NULL
) WITHOUT ROWID;
