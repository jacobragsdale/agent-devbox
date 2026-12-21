-- Managed applications (docs/apps.md, "Records"). One row per thing.
-- PostgreSQL is an enforcement point: every rule about who may see, change,
-- release or serve an app is decided from these rows, never from the source host.

CREATE TABLE IF NOT EXISTS apps (
    id                          TEXT PRIMARY KEY,
    -- Globally unique and never reused, so an origin or link never points at another app.
    slug                        TEXT NOT NULL UNIQUE,
    name                        TEXT NOT NULL,
    purpose                     TEXT NOT NULL,
    sbu                         TEXT NOT NULL,
    env_id                      TEXT NOT NULL,
    owner_id                    TEXT NOT NULL,
    owner_upn                   TEXT NOT NULL,
    -- Author name on saved commits; saves come from the pod, which has no caller identity.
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
    -- Writer session: one chat at a time may write.
    editor_session_id           TEXT,
    editor_session_holder_id    TEXT,
    editor_session_holder_upn   TEXT,
    editor_session_expires_at   TIMESTAMPTZ,
    access_revision             BIGINT NOT NULL DEFAULT 0,
    dev_revision                BIGINT NOT NULL DEFAULT 0,
    prod_revision               BIGINT NOT NULL DEFAULT 0,
    created_at                  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at                  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_apps_owner_id ON apps (owner_id);

CREATE TABLE IF NOT EXISTS releases (
    app_id                  TEXT NOT NULL REFERENCES apps (id),
    number                  INTEGER NOT NULL CHECK (number > 0),
    -- Opaque, passed to the build workflow and used to find its run.
    release_id              TEXT NOT NULL UNIQUE,
    source_commit           TEXT NOT NULL,
    template_version        TEXT NOT NULL,
    build_status            TEXT NOT NULL DEFAULT 'pending'
                            CHECK (build_status IN ('pending', 'dispatched', 'running', 'built', 'failed')),
    build_message           TEXT,
    build_run_id            BIGINT,
    build_run_attempt       INTEGER,
    build_artifact_name     TEXT,
    build_url               TEXT,
    image_digest            TEXT,
    evidence                JSONB,
    dev_requested           TEXT NOT NULL DEFAULT 'none' CHECK (dev_requested IN ('none', 'serve', 'stopped')),
    dev_observed            TEXT NOT NULL DEFAULT 'unknown'
                            CHECK (dev_observed IN ('unknown', 'progressing', 'serving', 'stopped', 'failed')),
    dev_revision            BIGINT NOT NULL DEFAULT 0,
    dev_expires_at          TIMESTAMPTZ,
    dev_observed_at         TIMESTAMPTZ,
    dev_message             TEXT,
    dev_host                TEXT,
    prod_requested          TEXT NOT NULL DEFAULT 'none' CHECK (prod_requested IN ('none', 'serve', 'stopped')),
    prod_observed           TEXT NOT NULL DEFAULT 'unknown'
                            CHECK (prod_observed IN ('unknown', 'progressing', 'serving', 'stopped', 'failed')),
    prod_revision           BIGINT NOT NULL DEFAULT 0,
    prod_expires_at         TIMESTAMPTZ,
    prod_observed_at        TIMESTAMPTZ,
    prod_message            TEXT,
    prod_host               TEXT,
    owner_confirmed_by      TEXT,
    owner_confirmed_by_upn  TEXT,
    owner_confirmed_at      TIMESTAMPTZ,
    created_by              TEXT NOT NULL,
    created_by_upn          TEXT NOT NULL,
    created_at              TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (app_id, number)
);

CREATE INDEX IF NOT EXISTS idx_releases_source_commit ON releases (app_id, source_commit);

-- A row exists only after confirmation.
CREATE TABLE IF NOT EXISTS grants (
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

CREATE UNIQUE INDEX IF NOT EXISTS idx_grants_unique_principal
    ON grants (app_id, scope, COALESCE(review_release, 0), principal_kind, principal_id);

-- Single-use, expiring, bound to the actor role and the exact change.
CREATE TABLE IF NOT EXISTS confirmations (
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

CREATE INDEX IF NOT EXISTS idx_confirmations_app_pending
    ON confirmations (app_id) WHERE state = 'pending';

-- Idempotency and crash recovery. Inputs are written before any source-host call,
-- so a retry rebuilds exactly the same commit.
CREATE TABLE IF NOT EXISTS operations (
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

CREATE INDEX IF NOT EXISTS idx_operations_app_pending
    ON operations (app_id) WHERE state = 'pending';

ALTER TABLE workspaces ADD COLUMN IF NOT EXISTS app_id TEXT REFERENCES apps (id);
ALTER TABLE workspaces ADD COLUMN IF NOT EXISTS disk_state TEXT
    CHECK (disk_state IN ('clean', 'dirty', 'unknown'));
ALTER TABLE workspaces ADD COLUMN IF NOT EXISTS held_until TIMESTAMPTZ;
ALTER TABLE workspaces ADD COLUMN IF NOT EXISTS held_reason TEXT;
ALTER TABLE workspaces ADD COLUMN IF NOT EXISTS held_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS idx_workspaces_app_id ON workspaces (app_id);
CREATE INDEX IF NOT EXISTS idx_workspaces_held_until
    ON workspaces (held_until) WHERE held_until IS NOT NULL;

-- A held disk leaves its owner's hands, so it no longer occupies its name: the app can
-- open a fresh workspace under the same name while the held one waits for disposal.
DROP INDEX IF EXISTS idx_workspaces_owner_slug_active;
CREATE UNIQUE INDEX IF NOT EXISTS idx_workspaces_owner_slug_live
    ON workspaces (owner_id, slug)
    WHERE desired_state <> 'deleted' AND held_until IS NULL;
