-- Managed applications (docs/apps.md, "Records"). One row per thing.
-- PostgreSQL is an enforcement point: every rule about who may see, change,
-- release or serve an app is decided from these rows, never from the source host.

CREATE TABLE apps (
    id                          TEXT PRIMARY KEY,
    -- Globally unique and never reused, so an origin or link never points at another app.
    slug                        TEXT NOT NULL UNIQUE,
    name                        TEXT NOT NULL,
    purpose                     TEXT NOT NULL,
    sbu                         TEXT NOT NULL,
    env_id                      TEXT NOT NULL,
    owner_id                    TEXT NOT NULL,
    owner_upn                   TEXT NOT NULL,
    -- Author name on saved commits.
    owner_name                  TEXT NOT NULL,
    state                       TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'paused')),
    pause_reason                TEXT,
    paused_by_upn               TEXT,
    paused_at                   TIMESTAMPTZ,
    data_mode                   TEXT NOT NULL DEFAULT 'synthetic',
    -- Immutable host-assigned repository ID. The name is informational only.
    repo_id                     BIGINT NOT NULL UNIQUE,
    repo_full_name              TEXT NOT NULL,
    template                    TEXT NOT NULL,
    template_version            TEXT NOT NULL,
    -- Frozen dependency paths of the template version, and the commit that holds their
    -- original bytes, for when that template version is no longer on disk.
    frozen_paths                JSONB NOT NULL DEFAULT '[]'::jsonb,
    initial_commit              TEXT NOT NULL,
    -- Draft pointer: the last saved commit on the `draft` branch.
    draft_commit                TEXT NOT NULL,
    draft_tree_digest           TEXT NOT NULL,
    draft_saved_at              TIMESTAMPTZ NOT NULL,
    draft_message               TEXT,
    -- After a rollback whose draft already had newer work: the owner is asked whether to
    -- keep that draft or start from the healthy release.
    rollback_release            INTEGER,
    rollback_draft_commit       TEXT,
    access_revision             BIGINT NOT NULL DEFAULT 0,
    dev_revision                BIGINT NOT NULL DEFAULT 0,
    prod_revision               BIGINT NOT NULL DEFAULT 0,
    created_at                  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at                  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_apps_owner_id ON apps (owner_id);

CREATE TABLE releases (
    app_id                  TEXT NOT NULL REFERENCES apps (id),
    number                  INTEGER NOT NULL CHECK (number > 0),
    -- Opaque, passed to the build workflow and used to find its run.
    release_id              TEXT NOT NULL UNIQUE,
    source_commit           TEXT NOT NULL,
    template_version        TEXT NOT NULL,
    build_status            TEXT NOT NULL DEFAULT 'pending'
                            CHECK (build_status IN ('pending', 'dispatched', 'running', 'built', 'failed')),
    -- The pipeline run's own state. `build_status` stays `running` after a successful run
    -- until the dev deployer reports the imported digest.
    build_run_state         TEXT
                            CHECK (build_run_state IN ('queued', 'running', 'succeeded', 'failed')),
    build_message           TEXT,
    build_run_id            BIGINT,
    build_run_attempt       INTEGER,
    build_artifact_name     TEXT,
    build_url               TEXT,
    -- Platform-repository commit of the run, checked against the build's evidence.
    build_pipeline_commit   TEXT,
    image_digest            TEXT,
    evidence                JSONB,
    dev_requested           TEXT NOT NULL DEFAULT 'none' CHECK (dev_requested IN ('none', 'serve', 'stopped')),
    dev_observed            TEXT NOT NULL DEFAULT 'unknown'
                            CHECK (dev_observed IN ('unknown', 'progressing', 'serving', 'stopped', 'failed')),
    dev_revision            BIGINT NOT NULL DEFAULT 0,
    -- The revision a deployer stamped on what it last reported, once accepted.
    dev_observed_revision   BIGINT,
    dev_expires_at          TIMESTAMPTZ,
    dev_observed_at         TIMESTAMPTZ,
    dev_message             TEXT,
    dev_host                TEXT,
    -- First time the dev deployer reported this release serving: promotion needs it, so the
    -- owner publishes the version reviewers saw.
    dev_served_at           TIMESTAMPTZ,
    prod_requested          TEXT NOT NULL DEFAULT 'none' CHECK (prod_requested IN ('none', 'serve', 'stopped')),
    prod_observed           TEXT NOT NULL DEFAULT 'unknown'
                            CHECK (prod_observed IN ('unknown', 'progressing', 'serving', 'stopped', 'failed')),
    prod_revision           BIGINT NOT NULL DEFAULT 0,
    prod_observed_revision  BIGINT,
    prod_expires_at         TIMESTAMPTZ,
    prod_observed_at        TIMESTAMPTZ,
    prod_message            TEXT,
    prod_host               TEXT,
    -- Last time prod was observed serving this release. Rollback defaults to the newest one.
    prod_last_healthy_at    TIMESTAMPTZ,
    -- The prod revision at which `main` and the repository stamps were last brought in line
    -- with this release. Retried on every report until it equals `prod_revision`.
    prod_published_revision BIGINT,
    -- The current prod request is a rollback: `main` is never moved for it.
    prod_rollback           BOOLEAN NOT NULL DEFAULT FALSE,
    -- Recorded by `admin reconcile` from what a deployer observed, not by a request.
    rediscovered            BOOLEAN NOT NULL DEFAULT FALSE,
    owner_confirmed_by      TEXT,
    owner_confirmed_by_upn  TEXT,
    owner_confirmed_at      TIMESTAMPTZ,
    created_by              TEXT NOT NULL,
    created_by_upn          TEXT NOT NULL,
    created_at              TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (app_id, number)
);

CREATE INDEX idx_releases_source_commit ON releases (app_id, source_commit);
CREATE UNIQUE INDEX idx_releases_dev_host
    ON releases (dev_host) WHERE dev_host IS NOT NULL;
CREATE INDEX idx_releases_build_open
    ON releases (build_status) WHERE build_status IN ('pending', 'dispatched', 'running');

-- The owner's working copy on its private address: which saved commit it must show, and
-- what the runner last said about that commit. A row that has not been asked for in a
-- while is stopped, and the next push wakes it.
CREATE TABLE previews (
    app_id        TEXT PRIMARY KEY REFERENCES apps (id),
    source_commit TEXT NOT NULL,
    requested_at  TIMESTAMPTZ NOT NULL,
    report        JSONB,
    screenshot    BYTEA,
    reported_at   TIMESTAMPTZ
);

-- A row exists only after confirmation.
CREATE TABLE grants (
    id                  TEXT PRIMARY KEY,
    app_id              TEXT NOT NULL REFERENCES apps (id),
    scope               TEXT NOT NULL CHECK (scope IN ('prod', 'review')),
    review_release      INTEGER,
    principal_kind      TEXT NOT NULL CHECK (principal_kind IN ('user', 'group')),
    -- Stable directory ID (AD objectGUID or Entra object ID), never a name.
    principal_id        TEXT NOT NULL,
    display_name        TEXT NOT NULL,
    expires_at          TIMESTAMPTZ,
    granted_by          TEXT NOT NULL,
    granted_by_upn      TEXT NOT NULL,
    granted_at          TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    confirmation_id     TEXT,
    -- Set by recovery for grants the database cannot prove, until the owner reconfirms.
    suspended_at        TIMESTAMPTZ,
    suspended_reason    TEXT,
    CHECK ((scope = 'review') = (review_release IS NOT NULL))
);

CREATE UNIQUE INDEX idx_grants_unique_principal
    ON grants (app_id, scope, COALESCE(review_release, 0), principal_kind, principal_id);

-- Single-use, expiring, bound to the actor role and the exact change.
CREATE TABLE confirmations (
    id                  TEXT PRIMARY KEY,
    app_id              TEXT NOT NULL REFERENCES apps (id),
    kind                TEXT NOT NULL CHECK (kind IN ('grant', 'audience_approval', 'release', 'rollback')),
    state               TEXT NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('pending', 'confirmed', 'rejected', 'expired', 'superseded')),
    required_role       TEXT NOT NULL CHECK (required_role IN ('owner', 'approver')),
    requested_by        TEXT NOT NULL,
    requested_by_upn    TEXT NOT NULL,
    summary             TEXT NOT NULL,
    payload             JSONB NOT NULL,
    access_revision     BIGINT NOT NULL,
    -- Release and rollback only: the prod revision it was requested at, so it never applies
    -- to a production that has since changed.
    prod_revision       BIGINT,
    image_digest        TEXT,
    release_number      INTEGER,
    operation_id        TEXT,
    -- The owner's confirmation an approver confirmation belongs to.
    parent_id           TEXT REFERENCES confirmations (id),
    expires_at          TIMESTAMPTZ NOT NULL,
    decided_by          TEXT,
    decided_by_upn      TEXT,
    decided_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_confirmations_app_pending
    ON confirmations (app_id) WHERE state = 'pending';
CREATE INDEX idx_confirmations_parent ON confirmations (parent_id);

-- Idempotency and crash recovery. Inputs are written before any source-host call,
-- so a retry rebuilds exactly the same commit.
CREATE TABLE operations (
    id          TEXT PRIMARY KEY,
    actor_id    TEXT NOT NULL,
    kind        TEXT NOT NULL,
    request_id  TEXT NOT NULL,
    -- No foreign key: an app create holds its app ID before the app row exists.
    app_id      TEXT,
    -- A value no other operation may hold, such as the slug an app create reserves.
    unique_key  TEXT UNIQUE,
    state       TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'done', 'failed')),
    input       JSONB NOT NULL,
    progress    JSONB NOT NULL DEFAULT '{}'::jsonb,
    result      JSONB,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (actor_id, kind, request_id)
);

CREATE INDEX idx_operations_app_pending
    ON operations (app_id) WHERE state = 'pending';

-- The last complete report of each deployer. Recovery reads it; an entry the database does
-- not know stays here and is shown as needing reconcile, never adopted silently.
CREATE TABLE observed_reports (
    target       TEXT PRIMARY KEY CHECK (target IN ('dev', 'prod')),
    report       JSONB NOT NULL,
    received_at  TIMESTAMPTZ NOT NULL
);

-- Single-use credentials (gateway sign-in codes). A second insert of an ID fails.
CREATE TABLE used_tokens (
    id          TEXT PRIMARY KEY,
    expires_at  TIMESTAMPTZ NOT NULL,
    used_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_used_tokens_expires_at ON used_tokens (expires_at);

-- `restore.sh` inserts `restore_pending` after restoring a dump; `admin reconcile` deletes
-- it once the after-restore pass has finished. While it is set no grant gives access and
-- no confirmation can be created or decided.
CREATE TABLE perch_control_flags (
    name    TEXT PRIMARY KEY,
    set_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE audit_events (
    id            TEXT PRIMARY KEY,
    actor_id      TEXT NOT NULL,
    actor_upn     TEXT NOT NULL,
    action        TEXT NOT NULL,
    allowed       BOOLEAN NOT NULL,
    detail_json   JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_audit_events_actor_id ON audit_events (actor_id);
CREATE INDEX idx_audit_events_created_at ON audit_events (created_at);
