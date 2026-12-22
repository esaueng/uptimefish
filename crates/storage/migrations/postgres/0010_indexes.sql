-- Indexes to match the queries, Postgres flavour. It differs from ../sqlite on
-- purpose.
--
-- The notification menu, behind every signed-in page, and the incidents page
-- read the newest incidents. Without this index Postgres reads and sorts
-- every incident there is; SQLite doesn't, so it goes without.
-- check_results_time, which SQLite drops here, stays: the prune needs it (see
-- `PRUNE_RESULTS` in src/postgres.rs).

-- Fail rather than queue behind a long transaction, which would hold up
-- every write queued behind this migration's lock. The build itself blocks
-- writes to incidents for a moment: they are few.
SET LOCAL lock_timeout = '10s';

CREATE INDEX incidents_started ON incidents (started_at, id);
