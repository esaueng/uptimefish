-- Whether a status page shows its account's theme pack, Postgres flavour.
-- Keep it in step with ../sqlite.

-- The theme pack itself is the account setting 'appearance.theme'. It is
-- laid over the Fish look only, so it shows on pages whose look is 'fish'.
-- Existing pages keep their look as it is.
ALTER TABLE status_pages ADD COLUMN use_theme BOOLEAN NOT NULL DEFAULT FALSE;
