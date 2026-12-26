-- Checks beyond the schedule, Postgres flavour. The same as ../sqlite but for
-- the lock.
--
-- A check that someone asked for soon after another is kept, flagged, and
-- left out of uptime: the rollups count it in extra_checks instead of checks
-- and up. See the results module.

-- Fail rather than queue behind a long transaction, which would hold up
-- every check queued behind this migration's lock. The change itself takes
-- no time: Postgres stores the default without rewriting the table.
SET LOCAL lock_timeout = '10s';

ALTER TABLE check_results ADD COLUMN extra BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE check_rollups ADD COLUMN extra_checks INTEGER NOT NULL DEFAULT 0;
