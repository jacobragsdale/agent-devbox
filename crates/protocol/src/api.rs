use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::catalog::{DirectoryKind, EnvSpec, GroupRef};

/// Routes that do not belong to one app.
pub mod routes {
    pub const HEALTHZ: &str = "/healthz";
    pub const WHOAMI: &str = "/api/v1/whoami";
    pub const ENVS: &str = "/api/v1/envs";
    pub const ENV_CHECK: &str = "/api/v1/envs/{sbu}/{name}/check";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhoamiResponse {
    pub principal_id: String,
    pub upn: String,
    pub display_name: String,
    pub directory: DirectoryKind,
    pub groups: Vec<GroupRef>,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvListResponse {
    pub envs: Vec<EnvSpec>,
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
