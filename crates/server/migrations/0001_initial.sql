-- Initial schema for agent-devbox control plane (v1).
-- Kubernetes is the source of truth for live pod run state; PostgreSQL owns
-- quotas, leases, pinned digests, host public keys, and immutable audit events.

CREATE TABLE IF NOT EXISTS workspaces (
    id                TEXT PRIMARY KEY,
    slug              TEXT NOT NULL,
    owner_id          TEXT NOT NULL,
    owner_upn         TEXT NOT NULL,
    env_id            TEXT NOT NULL,
    namespace         TEXT NOT NULL,
    pinned_digest     TEXT NOT NULL,
    repo_provider_id  TEXT,
    repo_url          TEXT,
    generation        BIGINT NOT NULL DEFAULT 1,
    desired_state     TEXT NOT NULL CHECK (desired_state IN ('running', 'stopped', 'deleted')),
    started_at        TIMESTAMPTZ,
    stop_at           TIMESTAMPTZ,
    hard_end          TIMESTAMPTZ,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_workspaces_owner_id
    ON workspaces (owner_id);

CREATE INDEX IF NOT EXISTS idx_workspaces_slug
    ON workspaces (slug);

CREATE INDEX IF NOT EXISTS idx_workspaces_desired_state
    ON workspaces (desired_state);

CREATE UNIQUE INDEX IF NOT EXISTS idx_workspaces_owner_slug_active
    ON workspaces (owner_id, slug)
    WHERE desired_state <> 'deleted';

CREATE TABLE IF NOT EXISTS workspace_host_keys (
    workspace_id  TEXT PRIMARY KEY REFERENCES workspaces (id) ON DELETE CASCADE,
    host_pubkey   TEXT NOT NULL,
    secret_name   TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS audit_events (
    id            TEXT PRIMARY KEY,
    actor_id      TEXT NOT NULL,
    actor_upn     TEXT NOT NULL,
    workspace_id  TEXT,
    action        TEXT NOT NULL,
    allowed       BOOLEAN NOT NULL,
    detail_json   JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_audit_events_actor_id
    ON audit_events (actor_id);

CREATE INDEX IF NOT EXISTS idx_audit_events_workspace_id
    ON audit_events (workspace_id);

CREATE INDEX IF NOT EXISTS idx_audit_events_created_at
    ON audit_events (created_at);
