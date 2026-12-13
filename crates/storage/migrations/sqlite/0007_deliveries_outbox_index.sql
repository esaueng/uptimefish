-- The delivery log's index on outbox_id, SQLite flavour. Keep it in step
-- with ../postgres, which builds it concurrently in a migration of its own.
CREATE INDEX deliveries_outbox ON deliveries (outbox_id)
    WHERE outbox_id IS NOT NULL;
