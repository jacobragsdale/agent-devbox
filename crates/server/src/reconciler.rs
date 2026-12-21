use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::json;

use crate::api_routes::ApiState;
use crate::auth::{evaluate_access, DirectoryError};
use crate::store::AuditEventRecord;

/// Summary of actions taken by a single reconciler / lease-reaper pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    pub checked: usize,
    pub reaped_expired: usize,
    /// Held disks deleted because their `held_until` passed.
    pub held_disposed: usize,
}

/// Summary of actions taken by a single directory revocation sweep.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RevocationReport {
    pub checked: usize,
    pub revoked: usize,
    pub directory_errors: usize,
}

/// Runs one lease-reaper + runtime-reconciliation pass at `now`.
///
/// Any running workspace where `now > stop_at` or `now > hard_end` is immediately
/// marked stopped, revoked on `tunnel`, and scaled to zero on the runtime. Held disks past
/// their `held_until` are deleted.
pub async fn reconcile_once(state: &ApiState, now: DateTime<Utc>) -> ReconcileReport {
    let apps = crate::apps::maintenance::apps_tick(state, now).await;
    if apps != crate::apps::maintenance::AppsTickReport::default() {
        tracing::debug!(?apps, "apps pass");
    }
    let mut report = ReconcileReport {
        held_disposed: crate::apps::disks::dispose_expired_holds(state, now).await,
        ..ReconcileReport::default()
    };
    let active = match state.store.list_active_workspaces().await {
        Ok(list) => list,
        Err(err) => {
            tracing::error!(error = %err, "reconciler failed to list active workspaces");
            return report;
        }
    };

    for ws in active {
        report.checked += 1;
        let expired = ws.stop_at.is_some_and(|s| now > s) || ws.hard_end.is_some_and(|h| now > h);
        if expired {
            tracing::info!(workspace_id = %ws.id, owner = %ws.owner_upn, "reaping expired workspace lease");
            let _ = state.store.set_workspace_stopped(&ws.id).await;
            state.notify_tunnel_revoke(&ws.id, "lease expired").await;
            if let Err(err) = state.runtime.scale_to_zero(&ws).await {
                tracing::warn!(workspace_id = %ws.id, error = %err, "scale_to_zero failed during reap");
            }
            let _ = state
                .store
                .record_audit(AuditEventRecord::new(
                    "system:reconciler",
                    "system",
                    Some(ws.id.clone()),
                    "ws.reap_expired",
                    true,
                    json!({ "stop_at": ws.stop_at, "hard_end": ws.hard_end }),
                ))
                .await;
            report.reaped_expired += 1;
        }
    }

    report
}

/// Runs one live directory revocation sweep bypassing the 60-second request cache.
///
/// On group removal, disabled account, or deleted account:
/// immediately notifies `tunnel` to sever open WebSockets, scales the pod to `0`,
/// and marks the workspace stopped.
pub async fn revocation_sweep_once(state: &ApiState) -> RevocationReport {
    let mut report = RevocationReport::default();
    let active = match state.store.list_active_workspaces().await {
        Ok(list) => list,
        Err(err) => {
            tracing::error!(error = %err, "revocation sweep failed to list active workspaces");
            return report;
        }
    };

    for ws in active {
        report.checked += 1;
        let identity = state
            .directory
            .lookup_by_principal_id_fresh(&ws.owner_id)
            .await;
        let resolved = match (identity, state.catalog.get(&ws.env_id)) {
            (Ok(identity), Some(env)) if identity.enabled => {
                state
                    .directory
                    .for_access(&identity, env.access.directory, true)
                    .await
            }
            (other, _) => other,
        };
        let reason = match resolved {
            Ok(identity) => {
                if !identity.enabled {
                    Some("account disabled in directory".to_string())
                } else if let Some(env) = state.catalog.get(&ws.env_id) {
                    let eval = evaluate_access(&identity, &env.access);
                    if !eval.allowed {
                        let missing: Vec<_> = eval
                            .missing_groups
                            .iter()
                            .map(|g| g.name.as_str())
                            .collect();
                        Some(format!("missing required group(s): {}", missing.join(", ")))
                    } else {
                        None
                    }
                } else {
                    Some("environment removed from catalog".to_string())
                }
            }
            Err(DirectoryError::NotFound(_)) => Some("account not found in directory".to_string()),
            Err(DirectoryError::Unavailable(err)) => {
                tracing::warn!(
                    workspace_id = %ws.id,
                    owner_id = %ws.owner_id,
                    error = %err,
                    "directory unavailable during revocation sweep; will retry"
                );
                report.directory_errors += 1;
                None
            }
        };

        if let Some(reason) = reason {
            tracing::warn!(
                workspace_id = %ws.id,
                owner = %ws.owner_upn,
                reason = %reason,
                "revoking workspace due to directory entitlement change"
            );
            // An app disk that is not known clean is held, never left to a later delete.
            if let Err(err) = crate::apps::disks::stop_revoked(state, &ws, Utc::now()).await {
                tracing::warn!(workspace_id = %ws.id, error = %err.message, "stopping a revoked workspace failed");
            }
            state.notify_tunnel_revoke(&ws.id, &reason).await;
            if let Err(err) = state.runtime.scale_to_zero(&ws).await {
                tracing::warn!(workspace_id = %ws.id, error = %err, "scale_to_zero failed during revocation");
            }
            let _ = state
                .store
                .record_audit(AuditEventRecord::new(
                    "system:revocation",
                    "system",
                    Some(ws.id.clone()),
                    "ws.revoked",
                    true,
                    json!({ "reason": reason }),
                ))
                .await;
            report.revoked += 1;
        }
    }

    report
}

/// Spawns background lease-reaper and directory revocation sweep tasks.
pub fn spawn_background_tasks(
    state: ApiState,
    reconcile_interval: Duration,
    revocation_interval: Duration,
) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
    let rec_state = state.clone();
    let rec_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(reconcile_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            reconcile_once(&rec_state, Utc::now()).await;
        }
    });

    let rev_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(revocation_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            revocation_sweep_once(&state).await;
        }
    });

    (rec_handle, rev_handle)
}
