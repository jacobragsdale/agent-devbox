//! Protect the only copy. An app workspace disk may hold work that is in no saved
//! draft, so it is deleted only when its helper reported it `clean` at a stop. Any other
//! disk is held: it leaves its owner's quota, shows in `app status`, and is disposed of
//! after `HELD_VOLUME_DAYS` unless an administrator discards, extends or returns it.

use agent_devbox_protocol::{
    limits, reasons, DiskState, HeldAction, HeldReleaseRequest, HeldVolumeView, PodStopRequest,
    WorkspaceDeleteResponse,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;

use crate::api_routes::{map_store_err, ApiState};
use crate::apps::app_store_err;
use crate::apps::save::recover_app_operations;
use crate::auth::CallerIdentity;
use crate::error::ApiError;
use crate::store::{disk_state_after_unreported_stop, AuditEventRecord, WorkspaceRecord};

pub const HOLD_REASON_DELETED: &str = "deleted while the disk may hold unsaved work";
pub const HOLD_REASON_REVOKED: &str = "access revoked";
/// Longest single extension an administrator can give a held disk.
pub const MAX_HOLD_EXTENSION_DAYS: u32 = 90;

pub fn hold_deadline(now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::days(limits::HELD_VOLUME_DAYS)
}

pub fn held_view(ws: &WorkspaceRecord) -> Option<HeldVolumeView> {
    Some(HeldVolumeView {
        workspace_id: ws.id.clone(),
        app_id: ws.app_id.clone().unwrap_or_default(),
        owner_upn: ws.owner_upn.clone(),
        reason: ws.held_reason.clone().unwrap_or_default(),
        disk_state: ws.disk_state.unwrap_or(DiskState::Unknown),
        held_at: ws.held_at.unwrap_or(ws.created_at),
        held_until: ws.held_until?,
    })
}

async fn audit(
    state: &ApiState,
    actor_id: &str,
    actor_upn: &str,
    ws_id: &str,
    action: &str,
    ok: bool,
    detail: serde_json::Value,
) {
    if let Err(err) = state
        .store
        .record_audit(AuditEventRecord::new(
            actor_id,
            actor_upn,
            Some(ws_id.to_string()),
            action,
            ok,
            detail,
        ))
        .await
    {
        tracing::warn!(error = %err, action = %action, "failed to record audit event");
    }
}

/// `DELETE /api/v1/workspaces/{id}` (and `ws rm`). A standalone workspace or a `clean`
/// app disk is deleted; any other app disk is held. A runtime delete that fails leaves the
/// workspace present (stopped) and reports the error.
pub async fn delete_workspace(
    state: &ApiState,
    ws: &WorkspaceRecord,
    actor_id: &str,
    actor_upn: &str,
) -> Result<WorkspaceDeleteResponse, ApiError> {
    if ws.is_held() {
        return Err(ApiError::conflict(format!(
            "the disk of workspace `{}` is already held",
            ws.slug
        ))
        .with_hint("An administrator can return or discard a held disk.")
        .with_details(json!({
            "reason": reasons::WORKSPACE_HELD,
            "workspace_id": ws.id,
            "held_until": ws.held_until,
        })));
    }
    state
        .notify_tunnel_revoke(&ws.id, "workspace deleted")
        .await;
    if let Some(app_id) = ws.app_id.as_deref() {
        crate::apps::session::clear_writer_session(state, app_id).await?;
    }

    // Deleting a running workspace stops it with no report, so its disk is not known clean.
    if ws.app_id.is_some() && disk_state_after_unreported_stop(ws) != Some(DiskState::Clean) {
        let now = Utc::now();
        if let Err(err) = state.runtime.scale_to_zero(ws).await {
            tracing::warn!(workspace_id = %ws.id, error = %err, "scale_to_zero failed while holding a disk");
        }
        let held = state
            .store
            .hold_workspace(&ws.id, hold_deadline(now), HOLD_REASON_DELETED, now)
            .await
            .map_err(map_store_err)?;
        audit(
            state,
            actor_id,
            actor_upn,
            &ws.id,
            "ws.held",
            true,
            json!({ "name": ws.slug, "reason": HOLD_REASON_DELETED, "disk_state": held.disk_state, "held_until": held.held_until }),
        )
        .await;
        return Ok(WorkspaceDeleteResponse {
            id: held.id,
            name: held.slug,
            deleted: false,
            held_until: held.held_until,
            held_reason: held.held_reason,
        });
    }

    if let Err(err) = state.runtime.delete_workspace(ws).await {
        // The claim may still exist, so the row must too: otherwise nothing ever retries
        // the delete and the disk is orphaned.
        tracing::warn!(workspace_id = %ws.id, error = %err, "delete_workspace failed");
        let _ = state.store.set_workspace_stopped(&ws.id).await;
        audit(
            state,
            actor_id,
            actor_upn,
            &ws.id,
            "ws.rm",
            false,
            json!({ "name": ws.slug, "error": err.to_string() }),
        )
        .await;
        return Err(ApiError::runtime(format!(
            "deleting workspace `{}` failed; it is stopped and still present: {err}",
            ws.slug
        ))
        .with_hint("Retry the delete."));
    }
    state
        .store
        .set_workspace_deleted(&ws.id)
        .await
        .map_err(map_store_err)?;
    audit(
        state,
        actor_id,
        actor_upn,
        &ws.id,
        "ws.rm",
        true,
        json!({ "name": ws.slug }),
    )
    .await;
    Ok(WorkspaceDeleteResponse {
        id: ws.id.clone(),
        name: ws.slug.clone(),
        deleted: true,
        held_until: None,
        held_reason: None,
    })
}

/// Records the disk state of a helper-initiated stop. A tree digest equal to the saved
/// draft's makes the disk `clean`, any other digest `dirty`. Without a digest the stop is
/// unreported and follows [`disk_state_after_unreported_stop`].
pub async fn stop_from_pod(
    state: &ApiState,
    ws: &WorkspaceRecord,
    report: Option<PodStopRequest>,
) -> Result<WorkspaceRecord, ApiError> {
    let digest = report.and_then(|r| r.tree_digest);
    match (ws.app_id.as_deref(), digest) {
        (Some(app_id), Some(digest)) => {
            let app = state
                .apps
                .get_app(app_id)
                .await
                .map_err(app_store_err)?
                .ok_or_else(|| ApiError::not_found("app not found"))?;
            // A save whose commit landed but whose bookkeeping did not still counts.
            let app = recover_app_operations(state, app).await?;
            let disk = if digest == app.draft.tree_digest {
                DiskState::Clean
            } else {
                DiskState::Dirty
            };
            state
                .store
                .set_workspace_stopped_reported(&ws.id, disk)
                .await
                .map_err(map_store_err)
        }
        _ => state
            .store
            .set_workspace_stopped(&ws.id)
            .await
            .map_err(map_store_err),
    }
}

/// Stops a workspace whose owner lost access. An app disk that is not known clean is
/// held, so the only copy of unsaved work outlives the revocation. The app record and the
/// live deployment are untouched.
pub async fn stop_revoked(
    state: &ApiState,
    ws: &WorkspaceRecord,
    now: DateTime<Utc>,
) -> Result<WorkspaceRecord, ApiError> {
    let stopped = state
        .store
        .set_workspace_stopped(&ws.id)
        .await
        .map_err(map_store_err)?;
    if stopped.app_id.is_none() || stopped.is_held() || stopped.disk_state == Some(DiskState::Clean)
    {
        return Ok(stopped);
    }
    let held = state
        .store
        .hold_workspace(&ws.id, hold_deadline(now), HOLD_REASON_REVOKED, now)
        .await
        .map_err(map_store_err)?;
    audit(
        state,
        "system:revocation",
        "system",
        &ws.id,
        "ws.held",
        true,
        json!({ "reason": HOLD_REASON_REVOKED, "disk_state": held.disk_state, "held_until": held.held_until }),
    )
    .await;
    Ok(held)
}

/// Deletes held disks whose `held_until` has passed. A disk whose runtime delete fails
/// stays held and is retried on the next pass.
pub async fn dispose_expired_holds(state: &ApiState, now: DateTime<Utc>) -> usize {
    let held = match state.store.list_held_workspaces(None).await {
        Ok(list) => list,
        Err(err) => {
            tracing::error!(error = %err, "reconciler failed to list held disks");
            return 0;
        }
    };
    let mut disposed = 0;
    for ws in held {
        if ws.held_until.is_none_or(|until| until > now) {
            continue;
        }
        if let Err(err) = state.runtime.delete_workspace(&ws).await {
            tracing::warn!(workspace_id = %ws.id, error = %err, "deleting an expired held disk failed");
            continue;
        }
        if let Err(err) = state.store.set_workspace_deleted(&ws.id).await {
            tracing::warn!(workspace_id = %ws.id, error = %err, "marking an expired held disk deleted failed");
            continue;
        }
        audit(
            state,
            "system:reconciler",
            "system",
            &ws.id,
            "ws.held_expired",
            true,
            json!({ "app_id": ws.app_id, "held_until": ws.held_until, "reason": ws.held_reason, "disk_state": ws.disk_state }),
        )
        .await;
        disposed += 1;
    }
    disposed
}

/// An administrator's decision about one held disk.
pub async fn release_held(
    state: &ApiState,
    workspace_id: &str,
    req: &HeldReleaseRequest,
    actor: &CallerIdentity,
) -> Result<WorkspaceRecord, ApiError> {
    if req.reason.trim().is_empty() {
        return Err(ApiError::invalid_input("a reason is required"));
    }
    let ws = state
        .store
        .get_workspace_by_id(workspace_id)
        .await
        .map_err(map_store_err)?
        .filter(WorkspaceRecord::is_held)
        .ok_or_else(|| ApiError::not_found(format!("no held disk `{workspace_id}`")))?;
    let now = Utc::now();
    let (action, updated) = match req.action {
        HeldAction::Discard => {
            state
                .runtime
                .delete_workspace(&ws)
                .await
                .map_err(|e| ApiError::runtime(format!("deleting the disk failed: {e}")))?;
            let deleted = state
                .store
                .set_workspace_deleted(&ws.id)
                .await
                .map_err(map_store_err)?;
            ("ws.held_discarded", deleted)
        }
        HeldAction::Extend => {
            let days = req
                .days
                .unwrap_or(limits::HELD_VOLUME_DAYS as u32)
                .clamp(1, MAX_HOLD_EXTENSION_DAYS);
            let base = ws.held_until.unwrap_or(now).max(now);
            let extended = state
                .store
                .extend_hold(&ws.id, base + Duration::days(i64::from(days)))
                .await
                .map_err(map_store_err)?;
            ("ws.held_extended", extended)
        }
        HeldAction::Return => {
            let returned = state
                .store
                .return_held(&ws.id)
                .await
                .map_err(map_store_err)?;
            ("ws.held_returned", returned)
        }
    };
    audit(
        state,
        &actor.principal_id,
        &actor.upn,
        &ws.id,
        action,
        true,
        json!({ "reason": req.reason, "days": req.days, "held_until": updated.held_until, "name": updated.slug }),
    )
    .await;
    Ok(updated)
}
