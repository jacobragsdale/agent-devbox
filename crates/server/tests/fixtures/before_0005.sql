CREATE TABLE _adb_schema_migrations (
    version BIGINT PRIMARY KEY, name TEXT NOT NULL, applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
INSERT INTO _adb_schema_migrations (version, name)
VALUES (1, '0001_initial'), (2, '0002_apps'), (3, '0003_apps_release'), (4, '0004_apps_hardening');

INSERT INTO apps (id, slug, name, purpose, sbu, env_id, owner_id, owner_upn, owner_name, repo_id,
    repo_full_name, template, template_version, initial_commit, draft_commit, draft_tree_digest,
    draft_saved_at, editor_session_id, editor_session_holder_id, editor_session_holder_upn,
    editor_session_expires_at)
VALUES ('oldapp000001', 'tracker', 'Tracker', 'Track milestones', 'fi', 'fi/python-data', 'bob',
    'bob@contoso.com', 'Bob', 1, 'contoso-apps/app-oldapp000001', 'mini', '1.0.0', 'aaaa', 'aaaa',
    'sha256:1', NOW(), 'es-1', 'bob', 'bob@contoso.com', NOW());

INSERT INTO workspaces (id, slug, owner_id, owner_upn, env_id, namespace, pinned_digest,
    desired_state, app_id, disk_state, held_until)
VALUES ('ws00000001', 'tracker', 'bob', 'bob@contoso.com', 'fi/python-data', 'adb-sbu-fi',
    'sha256:1', 'stopped', 'oldapp000001', 'dirty', NOW());
INSERT INTO workspace_host_keys (workspace_id, host_pubkey, secret_name)
VALUES ('ws00000001', 'fixture-public-key', 'fixture');
INSERT INTO audit_events (id, actor_id, actor_upn, workspace_id, action, allowed)
VALUES ('audit-1', 'bob', 'bob@contoso.com', 'ws00000001', 'ws.up', TRUE);
INSERT INTO adb_control_flags (name) VALUES ('workspace_sync:oldapp000001');
