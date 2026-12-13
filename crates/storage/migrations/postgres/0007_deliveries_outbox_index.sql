-- no-transaction
--
-- The delivery log's index on outbox_id, Postgres flavour. Keep it in step
-- with ../sqlite.
--
-- Built CONCURRENTLY, so the running server keeps reading and writing
-- deliveries while it scans the table: it takes only a SHARE UPDATE
-- EXCLUSIVE lock, which conflicts with no read or write. That cannot run in
-- a transaction, hence the directive above, nor next to another statement
-- (a multi-statement query is one implicit transaction), so this migration
-- is this one statement.
--
-- A concurrent build that fails or is cut off leaves an invalid index of
-- this name, and this migration unrecorded. The migrator drops such an
-- index before it runs again (see `CONCURRENT_INDEXES` in
-- src/postgres.rs), so `IF NOT EXISTS` only skips an index that was built
-- whole but not recorded.
CREATE INDEX CONCURRENTLY IF NOT EXISTS deliveries_outbox ON deliveries (outbox_id)
    WHERE outbox_id IS NOT NULL;
