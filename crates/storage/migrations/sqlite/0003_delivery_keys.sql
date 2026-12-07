-- Idempotency keys for the delivery log, SQLite flavour. Keep it in step
-- with ../postgres.

-- A sender picks a random key (32 lowercase hex digits) for each delivery
-- and retries a failed log write with the same key, so a write whose reply
-- was lost is stored once. Entries logged before keys, or without one, keep
-- NULL, which the partial index leaves out.
ALTER TABLE deliveries ADD COLUMN delivery_key TEXT;
CREATE UNIQUE INDEX deliveries_key ON deliveries (delivery_key) WHERE delivery_key IS NOT NULL;
