-- Indexes to match the queries, SQLite flavour. It differs from ../postgres on
-- purpose.
--
-- Only the prune used check_results_time, and it now goes monitor by monitor
-- (see `PRUNE_RESULTS` in src/sqlite.rs). Every check had to write this
-- index too: without it a check writes about a fifth less. The file keeps
-- its size, and new results fill the space.
DROP INDEX check_results_time;
