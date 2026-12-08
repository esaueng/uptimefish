-- Each status page's look, SQLite flavour. Keep it in step with ../postgres.

-- 'plain' is the neutral look every page had before; an owner can switch a
-- page to 'fish', the Uptime Fish look. Existing pages stay plain.
ALTER TABLE status_pages ADD COLUMN look TEXT NOT NULL DEFAULT 'plain'
    CHECK (look IN ('plain', 'fish'));
