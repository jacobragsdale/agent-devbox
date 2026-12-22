use std::sync::Arc;

use agent_devbox_protocol::{
    routes, Catalog, EnvCheckResponse, EnvListResponse, EnvSpec, WhoamiResponse,
};
use agent_devbox_source::SourceHost;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use serde_json::json;

use crate::apps::templates::TemplateSet;
use crate::apps::{AppSettings, AppStore};
use crate::auth::{authenticate_request, evaluate_access, CallerIdentity, DirectoryClient};
use crate::error::{ok_json, ApiError, ApiResult};
use crate::store::{AuditEventRecord, Store};

#[derive(Clone)]
pub struct ApiState {
    pub catalog: Arc<Catalog>,
    pub store: Store,
    pub directory: Arc<dyn DirectoryClient>,
    /// Signs viewer sessions, sign-in codes and CSRF tokens.
    pub jwt_secret: String,
    pub dev_auth: bool,
    /// Managed application records and their operations.
    pub apps: AppStore,
    /// Where app source is stored and built. Holds source-host credentials only: the API
    /// never holds app-cluster or registry credentials.
    pub source: Arc<dyn SourceHost>,
    pub templates: Arc<TemplateSet>,
    pub app_settings: AppSettings,
}

impl ApiState {
    pub(crate) async fn record_audit(
        &self,
        actor_id: &str,
        actor_upn: &str,
        action: &str,
        allowed: bool,
        detail: serde_json::Value,
    ) {
        let ev = AuditEventRecord::new(actor_id, actor_upn, action, allowed, detail);
        if let Err(err) = self.store.record_audit(ev).await {
            tracing::warn!(error = %err, action = %action, "failed to record audit event");
        }
    }
}

pub fn api_router(state: ApiState) -> Router {
    let router = Router::new()
        .route(routes::WHOAMI, get(whoami_handler))
        .route(routes::ENVS, get(env_list_handler))
        .route(routes::ENV_CHECK, get(env_check_handler));
    let mut router = crate::apps::routes::user_routes(router)
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate,
        ))
        // A browser signs in to this origin with Kerberos by itself, so a page elsewhere
        // must not be able to send it a change.
        .route_layer(axum::middleware::from_fn(reject_origin))
        .route(routes::HEALTHZ, get(healthz_handler));
    // Deployers and the gateway proxy hold their own secrets; app origins reach the
    // callback and logout without any.
    router = crate::apps::deployer_api::routes(router);
    router = crate::apps::gateway::public_routes(router);
    router = router.merge(crate::apps::portal::routes(state.clone()));
    router.with_state(state)
}

async fn healthz_handler() -> impl IntoResponse {
    Json(agent_devbox_protocol::Envelope::ok(
        json!({ "status": "ok" }),
    ))
}

/// Refuses requests made by a page. A browser adds `Origin` to every cross-site POST; no
/// client of these routes sends one.
async fn reject_origin(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if req.headers().contains_key(header::ORIGIN) {
        return ApiError::access_denied("browser Origin forbidden").into_response();
    }
    next.run(req).await
}

pub(crate) async fn authenticate(
    State(state): State<ApiState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let (caller, answer) =
        match authenticate_request(req.headers(), state.directory.as_ref(), state.dev_auth).await {
            Ok(auth) => auth,
            Err(err) => {
                let mut response = err.into_response();
                if state.directory.accepts_kerberos()
                    && response.status() == StatusCode::UNAUTHORIZED
                {
                    response.headers_mut().insert(
                        header::WWW_AUTHENTICATE,
                        header::HeaderValue::from_static("Negotiate"),
                    );
                }
                return response;
            }
        };
    req.extensions_mut().insert(caller);
    let mut response = next.run(req).await;
    if let Some(value) = answer.and_then(|s| s.parse().ok()) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

pub(crate) async fn check_env_access_or_err(
    state: &ApiState,
    caller: &CallerIdentity,
    env: &EnvSpec,
) -> Result<(), ApiError> {
    let resolved = state
        .directory
        .for_access(caller, env.access.directory, false)
        .await?;
    let eval = evaluate_access(&resolved, &env.access);
    if !eval.allowed {
        let missing_names: Vec<_> = eval
            .missing_groups
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        return Err(ApiError::access_denied(format!(
            "missing required security group(s) for `{}`: {}",
            env.id,
            missing_names.join(", ")
        ))
        .with_hint(format!(
            "{} ({})",
            env.access.request_instructions, env.access.request_url
        ))
        .with_details(json!({
            "env_id": env.id,
            "missing_groups": eval.missing_groups,
            "request_url": env.access.request_url,
            "request_instructions": env.access.request_instructions,
        })));
    }
    Ok(())
}

async fn whoami_handler(
    axum::Extension(caller): axum::Extension<CallerIdentity>,
) -> ApiResult<WhoamiResponse> {
    ok_json(WhoamiResponse {
        principal_id: caller.principal_id,
        upn: caller.upn,
        display_name: caller.display_name,
        directory: caller.directory,
        groups: caller.groups,
        checked_at: Utc::now(),
    })
}

async fn env_list_handler(State(state): State<ApiState>) -> ApiResult<EnvListResponse> {
    ok_json(EnvListResponse {
        envs: state.catalog.envs.clone(),
    })
}

async fn env_check_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path((sbu, name)): Path<(String, String)>,
) -> ApiResult<EnvCheckResponse> {
    let env_id = format!("{sbu}/{name}");
    let env = state
        .catalog
        .get(&env_id)
        .ok_or_else(|| ApiError::not_found(format!("environment `{env_id}` not found")))?;

    let resolved = state
        .directory
        .for_access(&caller, env.access.directory, false)
        .await?;
    let eval = evaluate_access(&resolved, &env.access);
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            "env.check",
            eval.allowed,
            json!({ "env_id": env.id, "missing_groups": eval.missing_groups }),
        )
        .await;

    ok_json(EnvCheckResponse {
        env_id: env.id.clone(),
        allowed: eval.allowed,
        directory: env.access.directory,
        matched_groups: eval.matched_groups,
        missing_groups: eval.missing_groups,
        request_url: env.access.request_url.clone(),
        request_instructions: env.access.request_instructions.clone(),
        checked_at: Utc::now(),
    })
}
