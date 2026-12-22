-- Apps are edited in a local folder and saved by their signed-in owner, so there are no
-- workspaces, disks or writer sessions. The disks themselves are in the cluster: see
-- "Upgrading from the version with workspaces" in docs/apps-operations.md first.
DROP TABLE IF EXISTS workspace_host_keys;
DROP TABLE IF EXISTS workspaces;

ALTER TABLE audit_events DROP COLUMN IF EXISTS workspace_id;
ALTER TABLE apps DROP COLUMN IF EXISTS editor_session_id;
ALTER TABLE apps DROP COLUMN IF EXISTS editor_session_holder_id;
ALTER TABLE apps DROP COLUMN IF EXISTS editor_session_holder_upn;
ALTER TABLE apps DROP COLUMN IF EXISTS editor_session_expires_at;
DELETE FROM adb_control_flags WHERE name LIKE 'workspace\_sync:%';
