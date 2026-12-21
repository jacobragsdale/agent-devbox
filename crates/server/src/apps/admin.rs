//! Administration of apps: the overview table, pause and resume, and reconcile. Every
//! route needs the administrator group (`--admin-group`). Administrators get no view of
//! an app's pages by their role.

use agent_devbox_protocol::{
    app_routes, AccessScope, AdminAppListResponse, AdminAppRow, AdminPauseRequest, ReconcileReport,
};
use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api_routes::{map_store_err, ApiState};
use crate::apps::deployer_api::{unknown_deployments, UnknownDeployment};
use crate::apps::overview::{app_summary, release_overview};
use crate::apps::release_store::{PauseInfo, RESTORE_PENDING};
use crate::apps::routes::require_admin;
use crate::apps::store::AppRecord;
use crate::apps::{app_store_err, recover};
use crate::auth::CallerIdentity;
use crate::error::{ok_json, ApiError, ApiResult};

const MAX_REASON_CHARS: usize = 500;

pub fn user_routes(router: Router<ApiState>) -> Router<ApiState> {
    router
        .route(app_routes::ADMIN_APPS, get(list_handler))
        .route(app_routes::ADMIN_APP_PAUSE, post(pause_handler))
        .route(app_routes::ADMIN_APP_RESUME, post(resume_handler))
        .route(app_routes::ADMIN_RECONCILE, post(reconcile_handler))
}

/// `AdminAppListResponse` plus the deployments that need reconcile. Local to the server:
/// the protocol type has no field for them, and clients ignore the extra one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminAppList {
    #[serde(flatten)]
    pub base: AdminAppListResponse,
    pub needs_reconcile: Vec<UnknownDeployment>,
    /// Set by `restore.sh`; cleared by `admin reconcile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_pending_since: Option<chrono::DateTime<Utc>>,
}

pub async fn admin_row(state: &ApiState, app: &AppRecord) -> Result<AdminAppRow, ApiError> {
    let overview = release_overview(state, app).await?;
    let now = Utc::now();
    let prod_grants = state
        .apps
        .list_grants(&app.id)
        .await
        .map_err(app_store_err)?
        .iter()
        .filter(|g| g.scope == AccessScope::Prod && g.is_active(now))
        .count() as u32;
    let held_volumes = state
        .store
        .list_held_workspaces(Some(&app.id))
        .await
        .map_err(map_store_err)?
        .len() as u32;
    Ok(AdminAppRow {
        app: app_summary(app, &overview),
        repo_id: app.repo_id,
        repo_full_name: app.repo_full_name.clone(),
        draft_commit: app.draft.commit.clone(),
        live: overview.live.clone(),
        reviews: overview.reviews.len() as u32,
        prod_grants,
        held_volumes,
    })
}

pub async fn admin_list(state: &ApiState) -> Result<AdminAppList, ApiError> {
    let apps = state.apps.list_apps().await.map_err(app_store_err)?;
    let mut rows = Vec::with_capacity(apps.len());
    for app in &apps {
        rows.push(admin_row(state, app).await?);
    }
    Ok(AdminAppList {
        base: AdminAppListResponse { apps: rows },
        needs_reconcile: unknown_deployments(state).await?,
        restore_pending_since: state
            .apps
            .get_control_flag(RESTORE_PENDING)
            .await
            .map_err(app_store_err)?,
    })
}

async fn list_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
) -> ApiResult<AdminAppList> {
    require_admin(&state, &caller).await?;
    ok_json(admin_list(&state).await?)
}

async fn any_app(state: &ApiState, key: &str) -> Result<AppRecord, ApiError> {
    state
        .apps
        .get_app(key)
        .await
        .map_err(app_store_err)?
        .ok_or_else(|| ApiError::not_found(format!("app `{key}` not found")))
}

/// Pauses an app: nobody, its owner included, can view it; deployers get `Paused` at a
/// higher revision on both targets; pending confirmations are superseded. Opening and
/// saving still work.
pub async fn pause(
    state: &ApiState,
    caller: &CallerIdentity,
    key: &str,
    reason: &str,
) -> Result<AdminAppRow, ApiError> {
    require_admin(state, caller).await?;
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(ApiError::invalid_input("a reason is required"));
    }
    if reason.chars().count() > MAX_REASON_CHARS || reason.chars().any(char::is_control) {
        return Err(ApiError::invalid_input(format!(
            "the reason must be one line of at most {MAX_REASON_CHARS} characters"
        )));
    }
    let app = any_app(state, key).await?;
    let (app, changed, superseded) = state
        .apps
        .set_app_paused(
            &app.id,
            Some(PauseInfo {
                reason: reason.to_string(),
                actor_upn: caller.upn.clone(),
            }),
            Utc::now(),
        )
        .await
        .map_err(app_store_err)?;
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            None,
            "app.admin.pause",
            true,
            json!({
                "app_id": app.id,
                "reason": reason,
                "changed": changed,
                "confirmations_superseded": superseded,
                "dev_revision": app.dev_revision,
                "prod_revision": app.prod_revision,
            }),
        )
        .await;
    admin_row(state, &app).await
}

pub async fn resume(
    state: &ApiState,
    caller: &CallerIdentity,
    key: &str,
) -> Result<AdminAppRow, ApiError> {
    require_admin(state, caller).await?;
    let app = any_app(state, key).await?;
    let (app, changed, _) = state
        .apps
        .set_app_paused(&app.id, None, Utc::now())
        .await
        .map_err(app_store_err)?;
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            None,
            "app.admin.resume",
            true,
            json!({
                "app_id": app.id,
                "changed": changed,
                "dev_revision": app.dev_revision,
                "prod_revision": app.prod_revision,
            }),
        )
        .await;
    admin_row(state, &app).await
}

async fn pause_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Json(req): Json<AdminPauseRequest>,
) -> ApiResult<AdminAppRow> {
    ok_json(pause(&state, &caller, &key, &req.reason).await?)
}

async fn resume_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
) -> ApiResult<AdminAppRow> {
    ok_json(resume(&state, &caller, &key).await?)
}

#[derive(Debug, Default, Deserialize)]
struct ReconcileQuery {
    #[serde(default)]
    after_restore: Option<bool>,
}

async fn reconcile_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Query(query): Query<ReconcileQuery>,
) -> ApiResult<ReconcileReport> {
    require_admin(&state, &caller).await?;
    ok_json(recover::reconcile(&state, &caller, query.after_restore.unwrap_or(false)).await?)
}
