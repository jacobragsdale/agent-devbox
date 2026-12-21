use std::collections::HashMap;
use std::sync::Arc;

use agent_devbox_protocol::{
    compute_heartbeat_stop_at, is_valid_workspace_id, DiskState, LeaseWindow, QuotaSummary,
    WorkspaceDesiredState,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Row};
use thiserror::Error;
use tokio::sync::RwLock;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("workspace not found")]
    NotFound,
    #[error("workspace name conflict: {0}")]
    Conflict(String),
    #[error("quota exceeded: {0}")]
    QuotaExceeded(String),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("invalid stored state: {0}")]
    InvalidState(String),
    #[error("{0} not found")]
    Missing(&'static str),
}

#[derive(Debug, Clone)]
pub struct WorkspaceRecord {
    pub id: String,
    pub slug: String,
    pub owner_id: String,
    pub owner_upn: String,
    pub env_id: String,
    pub namespace: String,
    pub pinned_digest: String,
    pub repo_provider_id: Option<String>,
    pub repo_url: Option<String>,
    pub generation: u64,
    pub desired_state: WorkspaceDesiredState,
    pub started_at: Option<DateTime<Utc>>,
    pub stop_at: Option<DateTime<Utc>>,
    pub hard_end: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// The managed application this workspace edits. `None` for a standalone workspace.
    pub app_id: Option<String>,
    /// Only meaningful for an app workspace. `None` for a standalone workspace.
    pub disk_state: Option<DiskState>,
    /// Set while the disk is held because it may hold the only copy of unsaved work.
    /// A held workspace is stopped, leaves its owner's quota and frees its name.
    pub held_until: Option<DateTime<Utc>>,
    pub held_reason: Option<String>,
    pub held_at: Option<DateTime<Utc>>,
}

impl WorkspaceRecord {
    pub fn is_held(&self) -> bool {
        self.held_until.is_some()
    }
}

/// Disk state after a stop that carries no helper report. `clean` survives only a stop
/// where nothing could have changed since the clean report, i.e. one of a workspace that
/// was not running. `dirty` stays `dirty`: it says more than `unknown`.
pub fn disk_state_after_unreported_stop(ws: &WorkspaceRecord) -> Option<DiskState> {
    if ws.app_id.is_none() {
        return ws.disk_state;
    }
    match (ws.desired_state, ws.disk_state) {
        (_, Some(DiskState::Dirty)) => Some(DiskState::Dirty),
        (WorkspaceDesiredState::Running, _) => Some(DiskState::Unknown),
        (_, None) => Some(DiskState::Unknown),
        (_, state) => state,
    }
}

pub fn disk_state_to_str(state: DiskState) -> &'static str {
    match state {
        DiskState::Clean => "clean",
        DiskState::Dirty => "dirty",
        DiskState::Unknown => "unknown",
    }
}

pub fn disk_state_from_str(raw: &str) -> Result<DiskState, StoreError> {
    match raw {
        "clean" => Ok(DiskState::Clean),
        "dirty" => Ok(DiskState::Dirty),
        "unknown" => Ok(DiskState::Unknown),
        other => Err(StoreError::InvalidState(format!(
            "unknown disk_state `{other}`"
        ))),
    }
}

#[derive(Debug, Clone)]
pub struct NewWorkspaceInput {
    pub id: String,
    pub slug: String,
    pub owner_id: String,
    pub owner_upn: String,
    pub env_id: String,
    pub namespace: String,
    pub pinned_digest: String,
    pub repo_provider_id: Option<String>,
    pub repo_url: Option<String>,
    pub lease: LeaseWindow,
    pub host_pubkey: String,
    pub secret_name: String,
    /// Links the workspace to an app. A new app disk starts `clean`: it holds nothing
    /// that is not in the saved draft.
    pub app_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HostKeyRecord {
    pub workspace_id: String,
    pub host_pubkey: String,
    pub secret_name: String,
}

#[derive(Debug, Clone)]
pub struct AuditEventRecord {
    pub id: String,
    pub actor_id: String,
    pub actor_upn: String,
    pub workspace_id: Option<String>,
    pub action: String,
    pub allowed: bool,
    pub detail_json: Value,
    pub created_at: DateTime<Utc>,
}

impl AuditEventRecord {
    pub fn new(
        actor_id: impl Into<String>,
        actor_upn: impl Into<String>,
        workspace_id: Option<String>,
        action: impl Into<String>,
        allowed: bool,
        detail_json: Value,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            actor_id: actor_id.into(),
            actor_upn: actor_upn.into(),
            workspace_id,
            action: action.into(),
            allowed,
            detail_json,
            created_at: Utc::now(),
        }
    }
}

const HELD_CONFLICT: &str = "the workspace disk is held for an administrator";

/// Name for a returned held disk whose name is in use again: `<name>-<id>`, at most 32
/// characters so it stays a valid workspace name.
pub fn returned_workspace_name(name: &str, id: &str) -> String {
    let keep = 32usize.saturating_sub(id.len() + 1);
    let prefix: String = name.chars().take(keep).collect();
    let prefix = prefix.trim_end_matches('-');
    if prefix.is_empty() {
        id.to_string()
    } else {
        format!("{prefix}-{id}")
    }
}

/// Generates an opaque 12-char lowercase alphanumeric workspace ID matching
/// `protocol::is_valid_workspace_id`.
pub fn generate_workspace_id() -> String {
    let raw = Uuid::new_v4().simple().to_string();
    let id = raw[..12].to_ascii_lowercase();
    debug_assert!(is_valid_workspace_id(&id));
    id
}

#[async_trait]
pub trait Store: Send + Sync {
    async fn upgrade_workspace(
        &self,
        previous: &WorkspaceRecord,
        digest: &str,
    ) -> Result<WorkspaceRecord, StoreError>;
    async fn create_workspace_with_quota(
        &self,
        input: NewWorkspaceInput,
        max_running_per_user: u32,
        max_total_per_user: u32,
    ) -> Result<WorkspaceRecord, StoreError>;

    async fn get_workspace_by_id(&self, id: &str) -> Result<Option<WorkspaceRecord>, StoreError>;

    async fn get_workspace_for_owner(
        &self,
        owner_id: &str,
        id_or_name: &str,
    ) -> Result<Option<WorkspaceRecord>, StoreError>;

    async fn list_workspaces_for_owner(
        &self,
        owner_id: &str,
    ) -> Result<Vec<WorkspaceRecord>, StoreError>;

    async fn list_active_workspaces(&self) -> Result<Vec<WorkspaceRecord>, StoreError>;

    async fn quota_for_owner(
        &self,
        owner_id: &str,
        max_running_per_user: u32,
        max_total_per_user: u32,
    ) -> Result<QuotaSummary, StoreError>;

    /// Atomically transitions a stopped workspace to `running` (incrementing `generation`)
    /// if the user has available running quota.
    async fn set_workspace_running(
        &self,
        id: &str,
        owner_id: &str,
        lease: LeaseWindow,
        max_running_per_user: u32,
    ) -> Result<WorkspaceRecord, StoreError>;

    /// Stops a workspace that carries no helper report. An app workspace that was
    /// running ends `unknown` unless it was `dirty` ([`disk_state_after_unreported_stop`]).
    async fn set_workspace_stopped(&self, id: &str) -> Result<WorkspaceRecord, StoreError>;

    /// Stops a workspace whose helper reported the state of its disk at the stop.
    async fn set_workspace_stopped_reported(
        &self,
        id: &str,
        disk_state: DiskState,
    ) -> Result<WorkspaceRecord, StoreError>;

    async fn set_workspace_deleted(&self, id: &str) -> Result<WorkspaceRecord, StoreError>;

    /// Records the disk state a save reported for a running app workspace.
    async fn set_disk_state(&self, id: &str, disk_state: DiskState) -> Result<(), StoreError>;

    /// Stops the workspace as [`Store::set_workspace_stopped`] does and holds its disk
    /// until `held_until`.
    async fn hold_workspace(
        &self,
        id: &str,
        held_until: DateTime<Utc>,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError>;

    /// Moves the disposal date of a held disk.
    async fn extend_hold(
        &self,
        id: &str,
        held_until: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError>;

    /// Hands a held disk back to its owner as a stopped workspace. When the owner has
    /// another live workspace of the same name, the returned one is renamed
    /// `<name>-<id>` so both stay addressable.
    async fn return_held(&self, id: &str) -> Result<WorkspaceRecord, StoreError>;

    /// Every held, not yet deleted disk (of one app when `app_id` is given), soonest
    /// disposal first.
    async fn list_held_workspaces(
        &self,
        app_id: Option<&str>,
    ) -> Result<Vec<WorkspaceRecord>, StoreError>;

    /// The app's current workspace: the newest one that is neither deleted nor held.
    async fn get_app_workspace(&self, app_id: &str) -> Result<Option<WorkspaceRecord>, StoreError>;

    async fn update_lease(
        &self,
        id: &str,
        stop_at: DateTime<Utc>,
        hard_end: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError>;

    /// Extends `stop_at` on an active tunnel heartbeat only when the workspace is
    /// still `running` and matches `generation`.
    async fn heartbeat_extend(
        &self,
        id: &str,
        generation: u64,
        now: DateTime<Utc>,
        extension_minutes: u32,
    ) -> Result<Option<(DateTime<Utc>, DateTime<Utc>)>, StoreError>;

    async fn get_host_key(&self, workspace_id: &str) -> Result<Option<HostKeyRecord>, StoreError>;

    async fn store_host_key(&self, record: HostKeyRecord) -> Result<(), StoreError>;

    async fn record_audit(&self, event: AuditEventRecord) -> Result<(), StoreError>;

    async fn list_audit_events(&self, limit: usize) -> Result<Vec<AuditEventRecord>, StoreError>;
}

fn state_to_str(state: WorkspaceDesiredState) -> &'static str {
    match state {
        WorkspaceDesiredState::Running => "running",
        WorkspaceDesiredState::Stopped => "stopped",
        WorkspaceDesiredState::Deleted => "deleted",
    }
}

fn str_to_state(raw: &str) -> Result<WorkspaceDesiredState, StoreError> {
    match raw {
        "running" => Ok(WorkspaceDesiredState::Running),
        "stopped" => Ok(WorkspaceDesiredState::Stopped),
        "deleted" => Ok(WorkspaceDesiredState::Deleted),
        other => Err(StoreError::InvalidState(format!(
            "unknown desired_state `{other}`"
        ))),
    }
}

#[derive(Default, Clone)]
struct MemoryData {
    workspaces: HashMap<String, WorkspaceRecord>,
    host_keys: HashMap<String, HostKeyRecord>,
    audit_events: Vec<AuditEventRecord>,
}

/// Thread-safe in-memory `Store` for fast tests and local development without PostgreSQL.
#[derive(Clone, Default)]
pub struct MemoryStore {
    inner: Arc<RwLock<MemoryData>>,
}

/// A copy of every record of a [`MemoryStore`], for backup-and-restore drills.
#[derive(Clone)]
pub struct MemoryStoreSnapshot(MemoryData);

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Copies every record, as a backup would.
    pub async fn snapshot(&self) -> MemoryStoreSnapshot {
        MemoryStoreSnapshot(self.inner.read().await.clone())
    }

    /// Replaces every record with a snapshot, as restoring a backup would.
    pub async fn restore(&self, snapshot: MemoryStoreSnapshot) {
        *self.inner.write().await = snapshot.0;
    }
}

#[async_trait]
impl Store for MemoryStore {
    async fn upgrade_workspace(
        &self,
        previous: &WorkspaceRecord,
        digest: &str,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let ws = data
            .workspaces
            .get_mut(&previous.id)
            .ok_or(StoreError::NotFound)?;
        if ws.generation != previous.generation
            || ws.desired_state != previous.desired_state
            || ws.desired_state == WorkspaceDesiredState::Deleted
        {
            return Err(StoreError::Conflict(
                "workspace changed during upgrade".into(),
            ));
        }
        ws.generation += 1;
        ws.pinned_digest = digest.to_owned();
        Ok(ws.clone())
    }

    async fn create_workspace_with_quota(
        &self,
        input: NewWorkspaceInput,
        max_running_per_user: u32,
        max_total_per_user: u32,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;

        let mut running = 0u32;
        let mut total = 0u32;
        for ws in data.workspaces.values() {
            if ws.owner_id == input.owner_id
                && ws.desired_state != WorkspaceDesiredState::Deleted
                && !ws.is_held()
            {
                total += 1;
                if ws.slug == input.slug {
                    return Err(StoreError::Conflict(format!(
                        "workspace `{}` already exists",
                        input.slug
                    )));
                }
                if ws.desired_state == WorkspaceDesiredState::Running {
                    running += 1;
                }
            }
        }

        if total >= max_total_per_user {
            return Err(StoreError::QuotaExceeded(format!(
                "total workspace limit reached ({total}/{max_total_per_user})"
            )));
        }
        if running >= max_running_per_user {
            return Err(StoreError::QuotaExceeded(format!(
                "running workspace limit reached ({running}/{max_running_per_user})"
            )));
        }

        let record = WorkspaceRecord {
            id: input.id.clone(),
            slug: input.slug,
            owner_id: input.owner_id,
            owner_upn: input.owner_upn,
            env_id: input.env_id,
            namespace: input.namespace,
            pinned_digest: input.pinned_digest,
            repo_provider_id: input.repo_provider_id,
            repo_url: input.repo_url,
            generation: 1,
            desired_state: WorkspaceDesiredState::Running,
            started_at: Some(input.lease.started_at),
            stop_at: Some(input.lease.stop_at),
            hard_end: Some(input.lease.hard_end),
            created_at: Utc::now(),
            disk_state: input.app_id.as_ref().map(|_| DiskState::Clean),
            app_id: input.app_id,
            held_until: None,
            held_reason: None,
            held_at: None,
        };

        data.workspaces.insert(input.id.clone(), record.clone());
        data.host_keys.insert(
            input.id.clone(),
            HostKeyRecord {
                workspace_id: input.id,
                host_pubkey: input.host_pubkey,
                secret_name: input.secret_name,
            },
        );
        Ok(record)
    }

    async fn get_workspace_by_id(&self, id: &str) -> Result<Option<WorkspaceRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(data
            .workspaces
            .get(id)
            .filter(|w| w.desired_state != WorkspaceDesiredState::Deleted)
            .cloned())
    }

    async fn get_workspace_for_owner(
        &self,
        owner_id: &str,
        id_or_name: &str,
    ) -> Result<Option<WorkspaceRecord>, StoreError> {
        let data = self.inner.read().await;
        // A held disk shares its name with the app's next workspace; the live one wins.
        let found = data
            .workspaces
            .values()
            .filter(|w| {
                w.owner_id == owner_id
                    && w.desired_state != WorkspaceDesiredState::Deleted
                    && (w.id == id_or_name || w.slug == id_or_name)
            })
            .min_by_key(|w| (w.is_held(), std::cmp::Reverse(w.created_at)));
        Ok(found.cloned())
    }

    async fn list_workspaces_for_owner(
        &self,
        owner_id: &str,
    ) -> Result<Vec<WorkspaceRecord>, StoreError> {
        let data = self.inner.read().await;
        let mut items: Vec<_> = data
            .workspaces
            .values()
            .filter(|w| w.owner_id == owner_id && w.desired_state != WorkspaceDesiredState::Deleted)
            .cloned()
            .collect();
        items.sort_by_key(|a| a.created_at);
        Ok(items)
    }

    async fn list_active_workspaces(&self) -> Result<Vec<WorkspaceRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(data
            .workspaces
            .values()
            .filter(|w| w.desired_state == WorkspaceDesiredState::Running)
            .cloned()
            .collect())
    }

    async fn quota_for_owner(
        &self,
        owner_id: &str,
        max_running_per_user: u32,
        max_total_per_user: u32,
    ) -> Result<QuotaSummary, StoreError> {
        let data = self.inner.read().await;
        let mut running = 0u32;
        let mut total = 0u32;
        for ws in data.workspaces.values() {
            if ws.owner_id == owner_id
                && ws.desired_state != WorkspaceDesiredState::Deleted
                && !ws.is_held()
            {
                total += 1;
                if ws.desired_state == WorkspaceDesiredState::Running {
                    running += 1;
                }
            }
        }
        Ok(QuotaSummary {
            running_workspaces: running,
            max_running_workspaces: max_running_per_user,
            total_workspaces: total,
            max_total_workspaces: max_total_per_user,
        })
    }

    async fn set_workspace_running(
        &self,
        id: &str,
        owner_id: &str,
        lease: LeaseWindow,
        max_running_per_user: u32,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let current = data.workspaces.get(id).ok_or(StoreError::NotFound)?;
        if current.is_held() {
            return Err(StoreError::Conflict(HELD_CONFLICT.into()));
        }
        let already_running = current.desired_state == WorkspaceDesiredState::Running;

        if !already_running {
            let running = data
                .workspaces
                .values()
                .filter(|w| {
                    w.owner_id == owner_id && w.desired_state == WorkspaceDesiredState::Running
                })
                .count() as u32;
            if running >= max_running_per_user {
                return Err(StoreError::QuotaExceeded(format!(
                    "running workspace limit reached ({running}/{max_running_per_user})"
                )));
            }
        }

        let ws = data.workspaces.get_mut(id).ok_or(StoreError::NotFound)?;
        if ws.desired_state == WorkspaceDesiredState::Deleted {
            return Err(StoreError::NotFound);
        }
        ws.desired_state = WorkspaceDesiredState::Running;
        ws.generation += 1;
        ws.started_at = Some(lease.started_at);
        ws.stop_at = Some(lease.stop_at);
        ws.hard_end = Some(lease.hard_end);
        Ok(ws.clone())
    }

    async fn set_workspace_stopped(&self, id: &str) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let ws = data.workspaces.get_mut(id).ok_or(StoreError::NotFound)?;
        if ws.desired_state == WorkspaceDesiredState::Deleted {
            return Err(StoreError::NotFound);
        }
        ws.disk_state = disk_state_after_unreported_stop(ws);
        ws.desired_state = WorkspaceDesiredState::Stopped;
        ws.stop_at = None;
        ws.hard_end = None;
        Ok(ws.clone())
    }

    async fn set_workspace_stopped_reported(
        &self,
        id: &str,
        disk_state: DiskState,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let ws = data.workspaces.get_mut(id).ok_or(StoreError::NotFound)?;
        if ws.desired_state == WorkspaceDesiredState::Deleted {
            return Err(StoreError::NotFound);
        }
        ws.disk_state = Some(disk_state);
        ws.desired_state = WorkspaceDesiredState::Stopped;
        ws.stop_at = None;
        ws.hard_end = None;
        Ok(ws.clone())
    }

    async fn set_disk_state(&self, id: &str, disk_state: DiskState) -> Result<(), StoreError> {
        let mut data = self.inner.write().await;
        let ws = data.workspaces.get_mut(id).ok_or(StoreError::NotFound)?;
        if ws.desired_state == WorkspaceDesiredState::Deleted {
            return Err(StoreError::NotFound);
        }
        ws.disk_state = Some(disk_state);
        Ok(())
    }

    async fn hold_workspace(
        &self,
        id: &str,
        held_until: DateTime<Utc>,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let ws = data.workspaces.get_mut(id).ok_or(StoreError::NotFound)?;
        if ws.desired_state == WorkspaceDesiredState::Deleted {
            return Err(StoreError::NotFound);
        }
        ws.disk_state = disk_state_after_unreported_stop(ws);
        ws.desired_state = WorkspaceDesiredState::Stopped;
        ws.stop_at = None;
        ws.hard_end = None;
        ws.held_until = Some(held_until);
        ws.held_reason = Some(reason.to_string());
        ws.held_at = Some(now);
        Ok(ws.clone())
    }

    async fn extend_hold(
        &self,
        id: &str,
        held_until: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let ws = data
            .workspaces
            .get_mut(id)
            .filter(|w| w.desired_state != WorkspaceDesiredState::Deleted && w.is_held())
            .ok_or(StoreError::NotFound)?;
        ws.held_until = Some(held_until);
        Ok(ws.clone())
    }

    async fn return_held(&self, id: &str) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let ws = data
            .workspaces
            .get(id)
            .filter(|w| w.desired_state != WorkspaceDesiredState::Deleted && w.is_held())
            .cloned()
            .ok_or(StoreError::NotFound)?;
        let name_taken = data.workspaces.values().any(|w| {
            w.id != ws.id
                && w.owner_id == ws.owner_id
                && w.slug == ws.slug
                && w.desired_state != WorkspaceDesiredState::Deleted
                && !w.is_held()
        });
        let entry = data.workspaces.get_mut(id).ok_or(StoreError::NotFound)?;
        if name_taken {
            entry.slug = returned_workspace_name(&ws.slug, &ws.id);
        }
        entry.held_until = None;
        entry.held_reason = None;
        entry.held_at = None;
        Ok(entry.clone())
    }

    async fn list_held_workspaces(
        &self,
        app_id: Option<&str>,
    ) -> Result<Vec<WorkspaceRecord>, StoreError> {
        let data = self.inner.read().await;
        let mut items: Vec<_> = data
            .workspaces
            .values()
            .filter(|w| {
                w.is_held()
                    && w.desired_state != WorkspaceDesiredState::Deleted
                    && app_id.is_none_or(|a| w.app_id.as_deref() == Some(a))
            })
            .cloned()
            .collect();
        items.sort_by_key(|w| (w.held_until, w.created_at));
        Ok(items)
    }

    async fn get_app_workspace(&self, app_id: &str) -> Result<Option<WorkspaceRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(data
            .workspaces
            .values()
            .filter(|w| {
                w.app_id.as_deref() == Some(app_id)
                    && w.desired_state != WorkspaceDesiredState::Deleted
                    && !w.is_held()
            })
            .max_by_key(|w| w.created_at)
            .cloned())
    }

    async fn set_workspace_deleted(&self, id: &str) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let ws = data.workspaces.get_mut(id).ok_or(StoreError::NotFound)?;
        ws.desired_state = WorkspaceDesiredState::Deleted;
        ws.stop_at = None;
        ws.hard_end = None;
        Ok(ws.clone())
    }

    async fn update_lease(
        &self,
        id: &str,
        stop_at: DateTime<Utc>,
        hard_end: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut data = self.inner.write().await;
        let ws = data.workspaces.get_mut(id).ok_or(StoreError::NotFound)?;
        if ws.desired_state != WorkspaceDesiredState::Running {
            return Err(StoreError::Conflict("workspace is not running".to_string()));
        }
        ws.stop_at = Some(stop_at);
        ws.hard_end = Some(hard_end);
        Ok(ws.clone())
    }

    async fn heartbeat_extend(
        &self,
        id: &str,
        generation: u64,
        now: DateTime<Utc>,
        extension_minutes: u32,
    ) -> Result<Option<(DateTime<Utc>, DateTime<Utc>)>, StoreError> {
        let mut data = self.inner.write().await;
        let Some(ws) = data.workspaces.get_mut(id) else {
            return Ok(None);
        };
        if ws.desired_state != WorkspaceDesiredState::Running || ws.generation != generation {
            return Ok(None);
        }
        let (Some(stop_at), Some(hard_end)) = (ws.stop_at, ws.hard_end) else {
            return Ok(None);
        };
        if now > hard_end || now > stop_at {
            return Ok(None);
        }
        let new_stop = compute_heartbeat_stop_at(now, stop_at, hard_end, extension_minutes);
        ws.stop_at = Some(new_stop);
        Ok(Some((new_stop, hard_end)))
    }

    async fn get_host_key(&self, workspace_id: &str) -> Result<Option<HostKeyRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(data.host_keys.get(workspace_id).cloned())
    }

    async fn store_host_key(&self, record: HostKeyRecord) -> Result<(), StoreError> {
        let mut data = self.inner.write().await;
        data.host_keys.insert(record.workspace_id.clone(), record);
        Ok(())
    }

    async fn record_audit(&self, event: AuditEventRecord) -> Result<(), StoreError> {
        let mut data = self.inner.write().await;
        data.audit_events.push(event);
        Ok(())
    }

    async fn list_audit_events(&self, limit: usize) -> Result<Vec<AuditEventRecord>, StoreError> {
        let data = self.inner.read().await;
        let start = data.audit_events.len().saturating_sub(limit);
        Ok(data.audit_events[start..].to_vec())
    }
}

/// PostgreSQL-backed `Store` using runtime queries (no compile-time `query!` macros).
#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    pub async fn connect_and_migrate(database_url: &str) -> Result<Self, StoreError> {
        let pool = PgPool::connect(database_url).await?;
        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }

    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Applies the numbered migrations in order, each once. Each runs in its own
    /// transaction under an advisory lock, so replicas starting together apply it once.
    pub async fn migrate(&self) -> Result<(), StoreError> {
        // Embedded SQL via sqlx::raw_sql because the workspace enables `sqlx/migrate`
        // without `sqlx/macros`.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS _adb_schema_migrations (
                version BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .execute(&self.pool)
        .await?;

        for (version, name, sql) in MIGRATIONS {
            let mut tx = self.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(MIGRATION_LOCK_KEY)
                .execute(&mut *tx)
                .await?;
            let applied: Option<(i64,)> =
                sqlx::query_as("SELECT version FROM _adb_schema_migrations WHERE version = $1")
                    .bind(version)
                    .fetch_optional(&mut *tx)
                    .await?;
            if applied.is_none() {
                sqlx::raw_sql(sql).execute(&mut *tx).await?;
                sqlx::query(
                    "INSERT INTO _adb_schema_migrations (version, name) VALUES ($1, $2) \
                     ON CONFLICT (version) DO NOTHING",
                )
                .bind(version)
                .bind(name)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }
}

/// Numbered migrations, applied in order. Never edit one that has shipped; add the next.
const MIGRATIONS: &[(i64, &str, &str)] = &[
    (
        1,
        "0001_initial",
        include_str!("../migrations/0001_initial.sql"),
    ),
    (2, "0002_apps", include_str!("../migrations/0002_apps.sql")),
    (
        3,
        "0003_apps_release",
        include_str!("../migrations/0003_apps_release.sql"),
    ),
    (
        4,
        "0004_apps_hardening",
        include_str!("../migrations/0004_apps_hardening.sql"),
    ),
];

/// Arbitrary constant shared by every API replica.
const MIGRATION_LOCK_KEY: i64 = 0x0adb_5c4e_3a00;

fn row_to_workspace(row: &sqlx::postgres::PgRow) -> Result<WorkspaceRecord, StoreError> {
    let desired_state_raw: String = row.try_get("desired_state")?;
    let generation_i64: i64 = row.try_get("generation")?;
    Ok(WorkspaceRecord {
        id: row.try_get("id")?,
        slug: row.try_get("slug")?,
        owner_id: row.try_get("owner_id")?,
        owner_upn: row.try_get("owner_upn")?,
        env_id: row.try_get("env_id")?,
        namespace: row.try_get("namespace")?,
        pinned_digest: row.try_get("pinned_digest")?,
        repo_provider_id: row.try_get("repo_provider_id")?,
        repo_url: row.try_get("repo_url")?,
        generation: generation_i64.max(0) as u64,
        desired_state: str_to_state(&desired_state_raw)?,
        started_at: row.try_get("started_at")?,
        stop_at: row.try_get("stop_at")?,
        hard_end: row.try_get("hard_end")?,
        created_at: row.try_get("created_at")?,
        app_id: row.try_get("app_id")?,
        disk_state: row
            .try_get::<Option<String>, _>("disk_state")?
            .as_deref()
            .map(disk_state_from_str)
            .transpose()?,
        held_until: row.try_get("held_until")?,
        held_reason: row.try_get("held_reason")?,
        held_at: row.try_get("held_at")?,
    })
}

const WS_SELECT_COLS: &str = "id, slug, owner_id, owner_upn, env_id, namespace, pinned_digest, repo_provider_id, repo_url, generation, desired_state, started_at, stop_at, hard_end, created_at, app_id, disk_state, held_until, held_reason, held_at";

/// SQL twin of [`disk_state_after_unreported_stop`]. `SET` expressions read the old row.
const UNREPORTED_STOP_DISK_STATE: &str = "CASE \
    WHEN app_id IS NULL THEN disk_state \
    WHEN disk_state = 'dirty' THEN 'dirty' \
    WHEN desired_state = 'running' OR disk_state IS NULL THEN 'unknown' \
    ELSE disk_state END";

#[async_trait]
impl Store for PgStore {
    async fn upgrade_workspace(
        &self,
        previous: &WorkspaceRecord,
        digest: &str,
    ) -> Result<WorkspaceRecord, StoreError> {
        let sql = format!(
            "UPDATE workspaces SET pinned_digest=$2, generation=generation+1
            WHERE id=$1 AND generation=$3 AND desired_state=$4 AND desired_state<>'deleted'
            RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(&previous.id)
            .bind(digest)
            .bind(previous.generation as i64)
            .bind(state_to_str(previous.desired_state))
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::Conflict("workspace changed during upgrade".into()))?;
        row_to_workspace(&row)
    }

    async fn create_workspace_with_quota(
        &self,
        input: NewWorkspaceInput,
        max_running_per_user: u32,
        max_total_per_user: u32,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut tx = self.pool.begin().await?;

        // Serialize quota checks per owner within this transaction.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&input.owner_id)
            .execute(&mut *tx)
            .await?;

        let existing: Option<(String,)> = sqlx::query_as(
            "SELECT id FROM workspaces WHERE owner_id = $1 AND slug = $2 AND desired_state <> 'deleted' AND held_until IS NULL LIMIT 1",
        )
        .bind(&input.owner_id)
        .bind(&input.slug)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_some() {
            return Err(StoreError::Conflict(format!(
                "workspace `{}` already exists",
                input.slug
            )));
        }

        let counts = sqlx::query(
            "SELECT \
                COUNT(*) FILTER (WHERE desired_state <> 'deleted' AND held_until IS NULL) AS total_count, \
                COUNT(*) FILTER (WHERE desired_state = 'running') AS running_count \
             FROM workspaces WHERE owner_id = $1",
        )
        .bind(&input.owner_id)
        .fetch_one(&mut *tx)
        .await?;

        let total: i64 = counts.try_get("total_count")?;
        let running: i64 = counts.try_get("running_count")?;

        if total >= i64::from(max_total_per_user) {
            return Err(StoreError::QuotaExceeded(format!(
                "total workspace limit reached ({total}/{max_total_per_user})"
            )));
        }
        if running >= i64::from(max_running_per_user) {
            return Err(StoreError::QuotaExceeded(format!(
                "running workspace limit reached ({running}/{max_running_per_user})"
            )));
        }

        let sql = format!(
            "INSERT INTO workspaces \
             (id, slug, owner_id, owner_upn, env_id, namespace, pinned_digest, repo_provider_id, repo_url, generation, desired_state, started_at, stop_at, hard_end, app_id, disk_state) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 1, 'running', $10, $11, $12, $13, $14) \
             RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(&input.id)
            .bind(&input.slug)
            .bind(&input.owner_id)
            .bind(&input.owner_upn)
            .bind(&input.env_id)
            .bind(&input.namespace)
            .bind(&input.pinned_digest)
            .bind(&input.repo_provider_id)
            .bind(&input.repo_url)
            .bind(input.lease.started_at)
            .bind(input.lease.stop_at)
            .bind(input.lease.hard_end)
            .bind(&input.app_id)
            .bind(input.app_id.as_ref().map(|_| "clean"))
            .fetch_one(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT INTO workspace_host_keys (workspace_id, host_pubkey, secret_name) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (workspace_id) DO UPDATE SET host_pubkey = EXCLUDED.host_pubkey, secret_name = EXCLUDED.secret_name",
        )
        .bind(&input.id)
        .bind(&input.host_pubkey)
        .bind(&input.secret_name)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        row_to_workspace(&row)
    }

    async fn get_workspace_by_id(&self, id: &str) -> Result<Option<WorkspaceRecord>, StoreError> {
        let sql = format!(
            "SELECT {WS_SELECT_COLS} FROM workspaces WHERE id = $1 AND desired_state <> 'deleted'"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_workspace).transpose()
    }

    async fn get_workspace_for_owner(
        &self,
        owner_id: &str,
        id_or_name: &str,
    ) -> Result<Option<WorkspaceRecord>, StoreError> {
        let sql = format!(
            "SELECT {WS_SELECT_COLS} FROM workspaces \
             WHERE owner_id = $1 AND desired_state <> 'deleted' AND (id = $2 OR slug = $2) \
             ORDER BY (held_until IS NOT NULL), created_at DESC \
             LIMIT 1"
        );
        let row = sqlx::query(&sql)
            .bind(owner_id)
            .bind(id_or_name)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_workspace).transpose()
    }

    async fn list_workspaces_for_owner(
        &self,
        owner_id: &str,
    ) -> Result<Vec<WorkspaceRecord>, StoreError> {
        let sql = format!(
            "SELECT {WS_SELECT_COLS} FROM workspaces \
             WHERE owner_id = $1 AND desired_state <> 'deleted' \
             ORDER BY created_at ASC"
        );
        let rows = sqlx::query(&sql)
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(row_to_workspace).collect()
    }

    async fn list_active_workspaces(&self) -> Result<Vec<WorkspaceRecord>, StoreError> {
        let sql =
            format!("SELECT {WS_SELECT_COLS} FROM workspaces WHERE desired_state = 'running'");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_workspace).collect()
    }

    async fn quota_for_owner(
        &self,
        owner_id: &str,
        max_running_per_user: u32,
        max_total_per_user: u32,
    ) -> Result<QuotaSummary, StoreError> {
        let counts = sqlx::query(
            "SELECT \
                COUNT(*) FILTER (WHERE desired_state <> 'deleted' AND held_until IS NULL) AS total_count, \
                COUNT(*) FILTER (WHERE desired_state = 'running') AS running_count \
             FROM workspaces WHERE owner_id = $1",
        )
        .bind(owner_id)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = counts.try_get("total_count")?;
        let running: i64 = counts.try_get("running_count")?;
        Ok(QuotaSummary {
            running_workspaces: running.max(0) as u32,
            max_running_workspaces: max_running_per_user,
            total_workspaces: total.max(0) as u32,
            max_total_workspaces: max_total_per_user,
        })
    }

    async fn set_workspace_running(
        &self,
        id: &str,
        owner_id: &str,
        lease: LeaseWindow,
        max_running_per_user: u32,
    ) -> Result<WorkspaceRecord, StoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(owner_id)
            .execute(&mut *tx)
            .await?;

        let cur = sqlx::query(
            "SELECT desired_state, held_until FROM workspaces WHERE id = $1 AND desired_state <> 'deleted' FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound)?;
        let cur_state: String = cur.try_get("desired_state")?;
        let held_until: Option<DateTime<Utc>> = cur.try_get("held_until")?;
        if held_until.is_some() {
            return Err(StoreError::Conflict(HELD_CONFLICT.into()));
        }

        if cur_state != state_to_str(WorkspaceDesiredState::Running) {
            let counts = sqlx::query(
                "SELECT COUNT(*) AS running_count FROM workspaces WHERE owner_id = $1 AND desired_state = 'running'",
            )
            .bind(owner_id)
            .fetch_one(&mut *tx)
            .await?;
            let running: i64 = counts.try_get("running_count")?;
            if running >= i64::from(max_running_per_user) {
                return Err(StoreError::QuotaExceeded(format!(
                    "running workspace limit reached ({running}/{max_running_per_user})"
                )));
            }
        }

        let sql = format!(
            "UPDATE workspaces \
             SET desired_state = 'running', generation = generation + 1, started_at = $2, stop_at = $3, hard_end = $4 \
             WHERE id = $1 \
             RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .bind(lease.started_at)
            .bind(lease.stop_at)
            .bind(lease.hard_end)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        row_to_workspace(&row)
    }

    async fn set_workspace_stopped(&self, id: &str) -> Result<WorkspaceRecord, StoreError> {
        let sql = format!(
            "UPDATE workspaces \
             SET desired_state = 'stopped', stop_at = NULL, hard_end = NULL, \
                 disk_state = {UNREPORTED_STOP_DISK_STATE} \
             WHERE id = $1 AND desired_state <> 'deleted' \
             RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::NotFound)?;
        row_to_workspace(&row)
    }

    async fn set_workspace_stopped_reported(
        &self,
        id: &str,
        disk_state: DiskState,
    ) -> Result<WorkspaceRecord, StoreError> {
        let sql = format!(
            "UPDATE workspaces \
             SET desired_state = 'stopped', stop_at = NULL, hard_end = NULL, disk_state = $2 \
             WHERE id = $1 AND desired_state <> 'deleted' \
             RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .bind(disk_state_to_str(disk_state))
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::NotFound)?;
        row_to_workspace(&row)
    }

    async fn set_disk_state(&self, id: &str, disk_state: DiskState) -> Result<(), StoreError> {
        let done = sqlx::query(
            "UPDATE workspaces SET disk_state = $2 WHERE id = $1 AND desired_state <> 'deleted'",
        )
        .bind(id)
        .bind(disk_state_to_str(disk_state))
        .execute(&self.pool)
        .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    async fn hold_workspace(
        &self,
        id: &str,
        held_until: DateTime<Utc>,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError> {
        let sql = format!(
            "UPDATE workspaces \
             SET desired_state = 'stopped', stop_at = NULL, hard_end = NULL, \
                 disk_state = {UNREPORTED_STOP_DISK_STATE}, \
                 held_until = $2, held_reason = $3, held_at = $4 \
             WHERE id = $1 AND desired_state <> 'deleted' \
             RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .bind(held_until)
            .bind(reason)
            .bind(now)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::NotFound)?;
        row_to_workspace(&row)
    }

    async fn extend_hold(
        &self,
        id: &str,
        held_until: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError> {
        let sql = format!(
            "UPDATE workspaces SET held_until = $2 \
             WHERE id = $1 AND desired_state <> 'deleted' AND held_until IS NOT NULL \
             RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .bind(held_until)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::NotFound)?;
        row_to_workspace(&row)
    }

    async fn return_held(&self, id: &str) -> Result<WorkspaceRecord, StoreError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT owner_id, slug FROM workspaces \
             WHERE id = $1 AND desired_state <> 'deleted' AND held_until IS NOT NULL",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound)?;
        let owner_id: String = row.try_get("owner_id")?;
        let slug: String = row.try_get("slug")?;
        // Same lock as quota checks: a concurrent create cannot take the name meanwhile.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&owner_id)
            .execute(&mut *tx)
            .await?;
        let taken: Option<(String,)> = sqlx::query_as(
            "SELECT id FROM workspaces WHERE owner_id = $1 AND slug = $2 AND id <> $3 \
             AND desired_state <> 'deleted' AND held_until IS NULL LIMIT 1",
        )
        .bind(&owner_id)
        .bind(&slug)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let name = if taken.is_some() {
            returned_workspace_name(&slug, id)
        } else {
            slug
        };
        let sql = format!(
            "UPDATE workspaces SET slug = $2, held_until = NULL, held_reason = NULL, held_at = NULL \
             WHERE id = $1 RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .bind(&name)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        row_to_workspace(&row)
    }

    async fn list_held_workspaces(
        &self,
        app_id: Option<&str>,
    ) -> Result<Vec<WorkspaceRecord>, StoreError> {
        let sql = format!(
            "SELECT {WS_SELECT_COLS} FROM workspaces \
             WHERE held_until IS NOT NULL AND desired_state <> 'deleted' \
             AND ($1::text IS NULL OR app_id = $1) \
             ORDER BY held_until ASC, created_at ASC"
        );
        let rows = sqlx::query(&sql).bind(app_id).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_workspace).collect()
    }

    async fn get_app_workspace(&self, app_id: &str) -> Result<Option<WorkspaceRecord>, StoreError> {
        let sql = format!(
            "SELECT {WS_SELECT_COLS} FROM workspaces \
             WHERE app_id = $1 AND desired_state <> 'deleted' AND held_until IS NULL \
             ORDER BY created_at DESC LIMIT 1"
        );
        let row = sqlx::query(&sql)
            .bind(app_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_workspace).transpose()
    }

    async fn set_workspace_deleted(&self, id: &str) -> Result<WorkspaceRecord, StoreError> {
        let sql = format!(
            "UPDATE workspaces \
             SET desired_state = 'deleted', stop_at = NULL, hard_end = NULL \
             WHERE id = $1 \
             RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::NotFound)?;
        row_to_workspace(&row)
    }

    async fn update_lease(
        &self,
        id: &str,
        stop_at: DateTime<Utc>,
        hard_end: DateTime<Utc>,
    ) -> Result<WorkspaceRecord, StoreError> {
        let sql = format!(
            "UPDATE workspaces \
             SET stop_at = $2, hard_end = $3 \
             WHERE id = $1 AND desired_state = 'running' \
             RETURNING {WS_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .bind(stop_at)
            .bind(hard_end)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::Conflict("workspace is not running".to_string()))?;
        row_to_workspace(&row)
    }

    async fn heartbeat_extend(
        &self,
        id: &str,
        generation: u64,
        now: DateTime<Utc>,
        extension_minutes: u32,
    ) -> Result<Option<(DateTime<Utc>, DateTime<Utc>)>, StoreError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT desired_state, generation, stop_at, hard_end \
             FROM workspaces WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let state_raw: String = row.try_get("desired_state")?;
        let gen_i64: i64 = row.try_get("generation")?;
        let stop_at: Option<DateTime<Utc>> = row.try_get("stop_at")?;
        let hard_end: Option<DateTime<Utc>> = row.try_get("hard_end")?;

        if state_raw != "running" || gen_i64.max(0) as u64 != generation {
            return Ok(None);
        }
        let (Some(stop_at), Some(hard_end)) = (stop_at, hard_end) else {
            return Ok(None);
        };
        if now > hard_end || now > stop_at {
            return Ok(None);
        }

        let new_stop = compute_heartbeat_stop_at(now, stop_at, hard_end, extension_minutes);
        sqlx::query("UPDATE workspaces SET stop_at = $2 WHERE id = $1")
            .bind(id)
            .bind(new_stop)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some((new_stop, hard_end)))
    }

    async fn get_host_key(&self, workspace_id: &str) -> Result<Option<HostKeyRecord>, StoreError> {
        let row = sqlx::query(
            "SELECT workspace_id, host_pubkey, secret_name FROM workspace_host_keys WHERE workspace_id = $1",
        )
        .bind(workspace_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row
            .map(|r| -> Result<HostKeyRecord, sqlx::Error> {
                Ok(HostKeyRecord {
                    workspace_id: r.try_get("workspace_id")?,
                    host_pubkey: r.try_get("host_pubkey")?,
                    secret_name: r.try_get("secret_name")?,
                })
            })
            .transpose()?)
    }

    async fn store_host_key(&self, record: HostKeyRecord) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO workspace_host_keys (workspace_id, host_pubkey, secret_name) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (workspace_id) DO UPDATE SET host_pubkey = EXCLUDED.host_pubkey, secret_name = EXCLUDED.secret_name",
        )
        .bind(&record.workspace_id)
        .bind(&record.host_pubkey)
        .bind(&record.secret_name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn record_audit(&self, event: AuditEventRecord) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO audit_events (id, actor_id, actor_upn, workspace_id, action, allowed, detail_json, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&event.id)
        .bind(&event.actor_id)
        .bind(&event.actor_upn)
        .bind(&event.workspace_id)
        .bind(&event.action)
        .bind(event.allowed)
        .bind(&event.detail_json)
        .bind(event.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_audit_events(&self, limit: usize) -> Result<Vec<AuditEventRecord>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, actor_id, actor_upn, workspace_id, action, allowed, detail_json, created_at \
             FROM audit_events ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit.min(1000) as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut events: Vec<AuditEventRecord> = rows
            .into_iter()
            .map(|r| -> Result<AuditEventRecord, sqlx::Error> {
                Ok(AuditEventRecord {
                    id: r.try_get("id")?,
                    actor_id: r.try_get("actor_id")?,
                    actor_upn: r.try_get("actor_upn")?,
                    workspace_id: r.try_get("workspace_id")?,
                    action: r.try_get("action")?,
                    allowed: r.try_get("allowed")?,
                    detail_json: r.try_get("detail_json")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect::<Result<_, _>>()?;
        events.reverse();
        Ok(events)
    }
}
