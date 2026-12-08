-- Each status page's look, Postgres flavour. Keep it in step with ../sqlite.

-- 'plain' is the neutral look every page had before; an owner can switch a
-- page to 'fish', the Uptime Fish look. Existing pages stay plain.
ALTER TABLE status_pages ADD COLUMN look TEXT NOT NULL DEFAULT 'plain'
    CHECK (look IN ('plain', 'fish'));
