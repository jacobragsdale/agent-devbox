use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::catalog::{DirectoryKind, EnvSpec, GroupRef};

/// Canonical API route constants shared by CLI, server (`--role api` / `--role tunnel`), and `pod-init`.
pub mod routes {
    pub const HEALTHZ: &str = "/healthz";
    pub const WHOAMI: &str = "/api/v1/whoami";
    pub const ENVS: &str = "/api/v1/envs";
    pub const WORKSPACES: &str = "/api/v1/workspaces";
    pub const WORKSPACE_UPGRADE: &str = "/api/v1/workspaces/{id_or_name}/upgrade";
    pub const POD_STATUS: &str = "/api/v1/pod/status";
    pub const POD_EXTEND: &str = "/api/v1/pod/extend";
    pub const POD_STOP: &str = "/api/v1/pod/stop";
    pub const POD_SKILLS_PREFIX: &str = "/api/v1/pod/skills";
    pub const TUNNEL_WS: &str = "/api/v1/tunnel/ws";
    pub const INTERNAL_HEARTBEAT: &str = "/internal/v1/tunnels/heartbeat";
    pub const INTERNAL_REVOKE: &str = "/internal/v1/tunnels/revoke";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaSummary {
    pub running_workspaces: u32,
    pub max_running_workspaces: u32,
    pub total_workspaces: u32,
    pub max_total_workspaces: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhoamiResponse {
    pub principal_id: String,
    pub upn: String,
    pub display_name: String,
    pub directory: DirectoryKind,
    pub groups: Vec<GroupRef>,
    pub quota: QuotaSummary,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvSummary {
    pub id: String,
    pub sbu: String,
    pub name: String,
    pub description: String,
    pub packages: Vec<String>,
    pub data_tier: crate::catalog::DataTier,
    pub data_classification: crate::catalog::DataClassification,
    pub default_lease_minutes: u32,
    pub max_lease_minutes: u32,
}

impl From<&EnvSpec> for EnvSummary {
    fn from(e: &EnvSpec) -> Self {
        Self {
            id: e.id.clone(),
            sbu: e.sbu.clone(),
            name: e.name.clone(),
            description: e.description.clone(),
            packages: e.packages.clone(),
            data_tier: e.data.tier,
            data_classification: e.data.classification,
            default_lease_minutes: e.runtime.default_lease_minutes,
            max_lease_minutes: e.runtime.max_lease_minutes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvListResponse {
    pub envs: Vec<EnvSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvShowResponse {
    pub env: EnvSpec,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvCheckResponse {
    pub env_id: String,
    pub allowed: bool,
    pub directory: DirectoryKind,
    pub matched_groups: Vec<GroupRef>,
    pub missing_groups: Vec<GroupRef>,
    pub request_url: String,
    pub request_instructions: String,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDesiredState {
    Running,
    Stopped,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRuntimeStatus {
    Pending,
    Running,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceView {
    pub id: String,
    pub name: String,
    pub env_id: String,
    pub namespace: String,
    pub owner_id: String,
    pub owner_upn: String,
    pub pinned_digest: String,
    pub catalog_digest: String,
    pub image_drift: bool,
    pub generation: u64,
    pub desired_state: WorkspaceDesiredState,
    pub status: WorkspaceRuntimeStatus,
    pub host_alias: String,
    pub host_public_key: String,
    pub ssh_principal: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hard_end: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// The managed application this workspace edits. Absent for a standalone workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    /// Set while the disk is held because it may contain unsaved work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceUpRequest {
    pub env_id: String,
    pub name: String,
    #[serde(default)]
    pub repo_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceUpResponse {
    pub workspace: WorkspaceView,
    pub created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceListResponse {
    pub workspaces: Vec<WorkspaceView>,
    pub quota: QuotaSummary,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceExtendRequest {
    /// Additional minutes requested (clamped to env's `max_lease_minutes`).
    #[serde(default)]
    pub minutes: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDeleteResponse {
    pub id: String,
    pub name: String,
    /// False when the disk was held instead of deleted.
    pub deleted: bool,
    /// Set when the disk may contain unsaved work. It is disposed of after this time
    /// unless an administrator releases it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_until: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshCertRequest {
    /// Client's OpenSSH public key line (`ssh-ed25519 AAAA...`).
    pub public_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshCertResponse {
    /// OpenSSH signed certificate line (`ssh-ed25519-cert-v01@openssh.com AAAA...`).
    pub certificate: String,
    pub principal: String,
    pub host_alias: String,
    pub host_public_key: String,
    pub workspace_id: String,
    pub generation: u64,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelTicketResponse {
    /// Short-lived, single-use signed JWT accepted by `--role tunnel`.
    pub ticket: String,
    /// Full `ws://` or `wss://` base URL of the tunnel relay.
    pub tunnel_ws_url: String,
    pub workspace_id: String,
    pub generation: u64,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelHeartbeatRequest {
    pub workspace_id: String,
    pub generation: u64,
    /// Set on the check before a connection is relayed; periodic heartbeats leave it false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub connecting: bool,
    /// The writer session the ticket names, on the check before a connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelHeartbeatResponse {
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hard_end: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRevokeRequest {
    pub workspace_id: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceUpgradeResponse {
    pub workspace: WorkspaceView,
    pub previous_digest: String,
}
