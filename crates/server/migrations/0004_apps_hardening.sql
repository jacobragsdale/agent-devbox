-- Restore marker and the records that bind deployer reports to what the API requested.

-- `restore.sh` inserts `restore_pending` after restoring a dump; `admin reconcile` deletes
-- it once the after-restore pass has finished. While it is set no grant gives access and
-- no confirmation can be created or decided.
CREATE TABLE IF NOT EXISTS adb_control_flags (
    name    text PRIMARY KEY,
    set_at  timestamptz NOT NULL DEFAULT now()
);

-- The current prod request is a rollback: `main` is never moved for it.
ALTER TABLE releases ADD COLUMN IF NOT EXISTS prod_rollback BOOLEAN NOT NULL DEFAULT FALSE;
-- The revision a deployer stamped on what it last reported, once accepted.
ALTER TABLE releases ADD COLUMN IF NOT EXISTS dev_observed_revision BIGINT;
ALTER TABLE releases ADD COLUMN IF NOT EXISTS prod_observed_revision BIGINT;
-- Platform-repository commit of the build run, checked against the build's evidence.
ALTER TABLE releases ADD COLUMN IF NOT EXISTS build_pipeline_commit TEXT;
