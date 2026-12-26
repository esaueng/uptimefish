-- Checks beyond the schedule, SQLite flavour. The same as ../postgres but for
-- its lock.
--
-- A check that someone asked for soon after another is kept, flagged, and
-- left out of uptime: the rollups count it in extra_checks instead of checks
-- and up. See the results module.
ALTER TABLE check_results ADD COLUMN extra BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE check_rollups ADD COLUMN extra_checks INTEGER NOT NULL DEFAULT 0;
