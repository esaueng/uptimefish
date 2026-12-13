-- Alert outbox, Postgres flavour. Keep it in step with ../sqlite.
--
-- A row is written in the transaction that opens or resolves an incident,
-- so an alert is owed exactly when its transition committed. The engine
-- marks it sent once every channel and subscriber has a final outcome. A
-- new engine sends unsent rows under an hour old: at least once.
--
-- Everything here is additive: new tables, and nullable columns without a
-- default on deliveries. The previous release never reads the tables, and
-- its deliveries insert names its columns, so it keeps working against a
-- database with this migration applied.
--
-- Nothing here reads deliveries, which can be large, so the ACCESS
-- EXCLUSIVE lock its ALTER takes is held only for catalog changes: the
-- columns have no default, and the foreign key is added NOT VALID, which
-- skips the scan that checks existing rows (all NULL here). It is still
-- enforced for every row written from now on, and its ON DELETE action
-- runs. The index on deliveries.outbox_id is built without blocking writes
-- by the next migration, 0007.

-- Fail rather than queue behind a long transaction of a server still
-- running the previous release, which would hold up every write queued
-- behind this migration's locks.
SET LOCAL lock_timeout = '10s';

CREATE TABLE alert_outbox (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id BIGINT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    monitor_id BIGINT NOT NULL REFERENCES monitors (id) ON DELETE CASCADE,
    -- NULL for a recovery that found no open incident.
    incident_id BIGINT REFERENCES incidents (id) ON DELETE SET NULL,
    event TEXT NOT NULL CHECK (event IN ('down', 'recovered')),
    -- What the alert says, fixed when it is raised. The target already has
    -- query strings and fragments removed.
    monitor_name TEXT NOT NULL,
    monitor_target TEXT NOT NULL,
    started_at BIGINT NOT NULL,
    resolved_at BIGINT,
    -- core::Failure as JSON, for a down alert.
    cause JSONB,
    created_at BIGINT NOT NULL,
    -- Epoch of the alert lease the raising engine ran under; NULL without
    -- one.
    raised_epoch BIGINT,
    -- Who delivers it now: an id per server process, and the epoch its
    -- engine runs under.
    owner TEXT NOT NULL,
    owner_epoch BIGINT,
    -- The current claim: a random token, new for each claim and for the
    -- engine that raised the row. Only its holder passes the fence or marks
    -- the row sent, so a job left over from an earlier claim stops, even
    -- one of the same process. A claim's retry finds its rows by it. An
    -- expiry sets it too, to the expiring claim's.
    claim_token TEXT NOT NULL,
    -- When its holder last touched it: wrote it, claimed it, or checked the
    -- fence before an attempt. By the database's clock, as is the idle
    -- check that compares it, so servers whose clocks disagree still agree
    -- on how long a row has gone untouched.
    claimed_at BIGINT NOT NULL,
    claims INTEGER NOT NULL DEFAULT 1,
    -- Handled: every channel and subscriber has a final outcome, or the
    -- row was superseded.
    sent_at BIGINT,
    -- Set once, by the first engine that finds it unsent past the replay
    -- window, so a lost alert is logged once.
    expired_at BIGINT,
    -- Until when its holder waits, by the database's clock, before its next
    -- attempt, as when a destination asked it to retry after a while. A
    -- claim of idle rows counts the row as touched until then.
    busy_until BIGINT,
    -- Set, with sent_at, by a claim that found this down alert's incident
    -- resolved and its recovery sent, or held by the claiming process: the
    -- down is not sent after its own recovery.
    superseded_at BIGINT,
    -- A down alert has a cause; a recovery has its time.
    CHECK ((event = 'down' AND cause IS NOT NULL AND resolved_at IS NULL)
        OR (event = 'recovered' AND cause IS NULL AND resolved_at IS NOT NULL))
);
CREATE INDEX alert_outbox_due ON alert_outbox (created_at)
    WHERE sent_at IS NULL AND expired_at IS NULL;
CREATE INDEX alert_outbox_created ON alert_outbox (created_at);
CREATE INDEX alert_outbox_monitor ON alert_outbox (monitor_id);
CREATE INDEX alert_outbox_claim ON alert_outbox (claim_token)
    WHERE sent_at IS NULL;
-- One alert per incident and event: a backstop under dual sending.
CREATE UNIQUE INDEX alert_outbox_once ON alert_outbox (incident_id, event)
    WHERE incident_id IS NOT NULL;

-- Every claim made, by its token: the process and epoch that made it. A
-- claim retried with its token is replayed only for them; the token under
-- any other process or epoch is refused, so it never hands one claim's
-- rows to another, nor gives two claims one token. Pruned with the outbox.
CREATE TABLE alert_outbox_claims (
    token TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    owner_epoch BIGINT,
    claimed_at BIGINT NOT NULL
);
CREATE INDEX alert_outbox_claims_claimed ON alert_outbox_claims (claimed_at);

-- The delivery log learns which outbox row, lease and subscriber an
-- attempt belongs to. All nullable, so the previous release's inserts,
-- which name their columns, still work. One statement, so one lock.
ALTER TABLE deliveries
    ADD COLUMN outbox_id BIGINT,
    ADD COLUMN lease_epoch BIGINT,
    -- No foreign key: an unsubscribe deletes the subscriber; the log stays.
    ADD COLUMN subscriber_id BIGINT,
    ADD CONSTRAINT deliveries_outbox_id_fkey FOREIGN KEY (outbox_id)
        REFERENCES alert_outbox (id) ON DELETE SET NULL NOT VALID;
