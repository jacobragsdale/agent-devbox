-- Releases, access, confirmations, the deployer contract and recovery (docs/apps.md,
-- "Release", "Viewing", "Recovery"). Additive only: 0002 is never edited.

-- The pipeline run's own state, recorded by build tracking. `build_status` stays
-- `running` after a successful run until the dev deployer reports the imported digest.
ALTER TABLE releases ADD COLUMN IF NOT EXISTS build_run_state TEXT
    CHECK (build_run_state IN ('queued', 'running', 'succeeded', 'failed'));
-- First time the dev deployer reported this release serving: promotion needs it, so the
-- owner publishes the version reviewers saw.
ALTER TABLE releases ADD COLUMN IF NOT EXISTS dev_served_at TIMESTAMPTZ;
-- Last time prod was observed serving this release. Rollback defaults to the newest one.
ALTER TABLE releases ADD COLUMN IF NOT EXISTS prod_last_healthy_at TIMESTAMPTZ;
-- The prod revision at which `main` and the repository stamps were last brought in line
-- with this release. Retried on every report until it equals `prod_revision`.
ALTER TABLE releases ADD COLUMN IF NOT EXISTS prod_published_revision BIGINT;
-- Recorded by `admin reconcile` from what a deployer observed, not by a request.
ALTER TABLE releases ADD COLUMN IF NOT EXISTS rediscovered BOOLEAN NOT NULL DEFAULT FALSE;

CREATE UNIQUE INDEX IF NOT EXISTS idx_releases_dev_host
    ON releases (dev_host) WHERE dev_host IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_releases_build_open
    ON releases (build_status) WHERE build_status IN ('pending', 'dispatched', 'running');

-- Release and rollback confirmations are also bound to the prod revision they were
-- requested at, so a confirmation never applies to a production that has since changed.
ALTER TABLE confirmations ADD COLUMN IF NOT EXISTS prod_revision BIGINT;
CREATE INDEX IF NOT EXISTS idx_confirmations_parent ON confirmations (parent_id);

-- After a rollback whose draft already had newer work: the owner is asked whether to keep
-- that draft or start from the healthy release. Asked while the draft is still here.
ALTER TABLE apps ADD COLUMN IF NOT EXISTS rollback_release INTEGER;
ALTER TABLE apps ADD COLUMN IF NOT EXISTS rollback_draft_commit TEXT;

-- The last complete report of each deployer. Recovery reads it; an entry the database does
-- not know stays here and is shown as needing reconcile, never adopted silently.
CREATE TABLE IF NOT EXISTS observed_reports (
    target       TEXT PRIMARY KEY CHECK (target IN ('dev', 'prod')),
    report       JSONB NOT NULL,
    received_at  TIMESTAMPTZ NOT NULL
);

-- Single-use credentials (gateway sign-in codes). A second insert of an ID fails.
CREATE TABLE IF NOT EXISTS used_tokens (
    id          TEXT PRIMARY KEY,
    expires_at  TIMESTAMPTZ NOT NULL,
    used_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_used_tokens_expires_at ON used_tokens (expires_at);
