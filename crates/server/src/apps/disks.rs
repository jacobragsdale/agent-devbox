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
use crate::apps::save::recover_app_operations;
use crate::apps::{app_store_err, ensure_no_restore_pending};
use crate::auth::CallerIdentity;
use crate::error::ApiError;
use crate::store::WorkspaceRecord;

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

/// Stops a workspace: the pod, then the record, then its open tunnels. When the pod cannot
/// be scaled down the record stays `running`, so the caller sees the error and the lease
/// reaper or the revocation sweep tries again; the tunnels are cut either way. Without a
/// reported `disk` state, a running app's disk is no longer known clean.
pub async fn stop_workspace(
    state: &ApiState,
    ws: &WorkspaceRecord,
    why: &str,
    disk: Option<DiskState>,
) -> Result<WorkspaceRecord, ApiError> {
    let stopped = match state.runtime.scale_to_zero(ws).await {
        Ok(()) => state
            .store
            .set_workspace_stopped(ws, disk)
            .await
            .map_err(map_store_err),
        Err(err) => Err(ApiError::runtime(format!(
            "could not stop workspace `{}`: {err}",
            ws.slug
        ))
        .with_hint("Try again.")),
    };
    state.notify_tunnel_revoke(&ws.id, why).await;
    stopped
}

/// Holds a stopped app disk that is not known clean, and records who caused it.
async fn hold(
    state: &ApiState,
    ws: &WorkspaceRecord,
    reason: &str,
    now: DateTime<Utc>,
    (actor_id, actor_upn): (&str, &str),
) -> Result<WorkspaceRecord, ApiError> {
    let held = state
        .store
        .hold_workspace(&ws.id, hold_deadline(now), reason, now)
        .await
        .map_err(map_store_err)?;
    state
        .record_audit(
            actor_id,
            actor_upn,
            Some(&ws.id),
            "ws.held",
            true,
            json!({ "name": ws.slug, "reason": reason, "disk_state": held.disk_state, "held_until": held.held_until }),
        )
        .await;
    Ok(held)
}

fn may_hold_unsaved_work(ws: &WorkspaceRecord) -> bool {
    ws.app_id.is_some() && ws.disk_state != Some(DiskState::Clean)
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
    if let Some(app_id) = ws.app_id.as_deref() {
        crate::apps::session::clear_writer_session(state, app_id).await?;
    }
    // Stopped first, with no report, so the disk of a running app is not known clean.
    let ws = stop_workspace(state, ws, "workspace deleted", None).await?;
    if may_hold_unsaved_work(&ws) {
        let held = hold(
            state,
            &ws,
            HOLD_REASON_DELETED,
            Utc::now(),
            (actor_id, actor_upn),
        )
        .await?;
        return Ok(WorkspaceDeleteResponse {
            id: held.id,
            name: held.slug,
            deleted: false,
            held_until: held.held_until,
            held_reason: held.held_reason,
        });
    }

    // While the claim may still exist the record must too: otherwise nothing ever retries
    // the delete and the disk is orphaned.
    let deleted = state.runtime.delete_workspace(&ws).await;
    if deleted.is_ok() {
        state
            .store
            .set_workspace_deleted(&ws.id)
            .await
            .map_err(map_store_err)?;
    }
    state
        .record_audit(
            actor_id,
            actor_upn,
            Some(&ws.id),
            "ws.rm",
            deleted.is_ok(),
            json!({ "name": ws.slug, "error": deleted.as_ref().err().map(ToString::to_string) }),
        )
        .await;
    if let Err(err) = deleted {
        return Err(ApiError::runtime(format!(
            "deleting workspace `{}` failed; it is stopped and still present: {err}",
            ws.slug
        ))
        .with_hint("Retry the delete."));
    }
    Ok(WorkspaceDeleteResponse {
        id: ws.id,
        name: ws.slug,
        deleted: true,
        held_until: None,
        held_reason: None,
    })
}

/// Stops a workspace whose helper may have reported its tree digest. A digest equal to the
/// saved draft's makes the disk `clean`, any other digest `dirty`.
pub async fn stop_from_pod(
    state: &ApiState,
    ws: &WorkspaceRecord,
    why: &str,
    report: PodStopRequest,
) -> Result<WorkspaceRecord, ApiError> {
    let disk = match (ws.app_id.as_deref(), report.tree_digest) {
        (Some(app_id), Some(digest)) => {
            let app = state
                .apps
                .get_app(app_id)
                .await
                .map_err(app_store_err)?
                .ok_or_else(|| ApiError::not_found("app not found"))?;
            // A save whose commit landed but whose bookkeeping did not still counts.
            let app = recover_app_operations(state, app).await?;
            Some(if digest == app.draft.tree_digest {
                DiskState::Clean
            } else {
                DiskState::Dirty
            })
        }
        _ => None,
    };
    stop_workspace(state, ws, why, disk).await
}

/// Stops a workspace whose owner lost access. An app disk that is not known clean is
/// held, so the only copy of unsaved work outlives the revocation. The app record and the
/// live deployment are untouched.
pub async fn stop_revoked(
    state: &ApiState,
    ws: &WorkspaceRecord,
    why: &str,
    now: DateTime<Utc>,
) -> Result<WorkspaceRecord, ApiError> {
    let stopped = stop_workspace(state, ws, why, None).await?;
    if stopped.is_held() || !may_hold_unsaved_work(&stopped) {
        return Ok(stopped);
    }
    hold(
        state,
        &stopped,
        HOLD_REASON_REVOKED,
        now,
        ("system:revocation", "system"),
    )
    .await
}

/// Deletes held disks whose `held_until` has passed. A disk whose runtime delete fails
/// stays held and is retried on the next pass. Nothing is deleted while a restored
/// database waits for `admin reconcile`: its holds may predate a return.
pub async fn dispose_expired_holds(state: &ApiState, now: DateTime<Utc>) -> usize {
    if let Err(err) = ensure_no_restore_pending(state).await {
        tracing::warn!(error = %err.message, "held disks are kept");
        return 0;
    }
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
        state
            .record_audit(
                "system:reconciler",
                "system",
                Some(&ws.id),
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
    state
        .record_audit(
            &actor.principal_id,
            &actor.upn,
            Some(&ws.id),
            action,
            true,
            json!({ "reason": req.reason, "days": req.days, "held_until": updated.held_until, "name": updated.slug }),
        )
        .await;
    Ok(updated)
}
