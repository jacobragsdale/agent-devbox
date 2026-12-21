use std::sync::Arc;

use agent_devbox_protocol::{
    compute_explicit_extend, compute_initial_lease, is_valid_workspace_name, routes,
    workspace_host_alias, workspace_ssh_principal, Catalog, EnvCheckResponse, EnvListResponse,
    EnvShowResponse, EnvSpec, EnvSummary, ErrorCode, PodStopRequest, SshCertRequest,
    SshCertResponse, TunnelHeartbeatRequest, TunnelHeartbeatResponse, TunnelRevokeRequest,
    TunnelTicketResponse, WhoamiResponse, WorkspaceDeleteResponse, WorkspaceDesiredState,
    WorkspaceExtendRequest, WorkspaceListResponse, WorkspaceRuntimeStatus, WorkspaceUpRequest,
    WorkspaceUpResponse, WorkspaceView,
};
use agent_devbox_source::SourceHost;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde_json::json;

use crate::apps::disks::{stop_from_pod, stop_workspace};
use crate::apps::templates::TemplateSet;
use crate::apps::{AppSettings, AppStore};
use crate::auth::{
    authenticate_request, evaluate_access, extract_bearer_token, sign_token,
    verify_internal_secret, verify_token, CallerIdentity, DirectoryClient, PodClaims, TicketClaims,
    POD_TOKEN, TUNNEL_TICKET,
};
use crate::error::{ok_json, ApiError, ApiResult};
use crate::runtime::{secret_name as k8s_secret_name, WorkspaceRuntime};
use crate::skills::{SkillCache, SkillError};
use crate::ssh_ca::{generate_host_keypair, SshCa, DEFAULT_USER_CERT_TTL_SECS};
use crate::store::{
    generate_workspace_id, AuditEventRecord, NewWorkspaceInput, Store, StoreError, WorkspaceRecord,
};
use crate::tunnel::reject_origin;

/// How long a workspace that was just started may have no pod.
const START_GRACE_SECS: i64 = 60;
pub const TUNNEL_TICKET_TTL_SECS: i64 = 60;

#[derive(Clone)]
pub struct ApiState {
    pub catalog: Arc<Catalog>,
    pub store: Store,
    pub directory: Arc<dyn DirectoryClient>,
    pub runtime: Arc<dyn WorkspaceRuntime>,
    pub ssh_ca: Arc<SshCa>,
    pub skills: Arc<SkillCache>,
    pub jwt_secret: String,
    /// Signs tunnel tickets only. The relay holds it too.
    pub ticket_secret: String,
    pub internal_secret: String,
    pub dev_auth: bool,
    pub tunnel_public_ws_url: String,
    pub tunnel_internal_url: String,
    pub max_running_per_user: u32,
    pub max_total_per_user: u32,
    pub heartbeat_extension_minutes: u32,
    pub http_client: reqwest::Client,
    /// Managed application records and their operations.
    pub apps: AppStore,
    /// Where app source is stored and built. Holds source-host credentials only: the API
    /// never holds app-cluster or registry credentials.
    pub source: Arc<dyn SourceHost>,
    pub templates: Arc<TemplateSet>,
    pub app_settings: AppSettings,
}

impl ApiState {
    /// Notifies `agent-devbox-tunnel` to immediately sever all open WebSockets for `workspace_id`.
    pub async fn notify_tunnel_revoke(&self, workspace_id: &str, reason: &str) {
        let url = format!("{}{}", self.tunnel_internal_url, routes::INTERNAL_REVOKE);
        let req = TunnelRevokeRequest {
            workspace_id: workspace_id.to_string(),
            reason: reason.to_string(),
        };
        if let Err(err) = self
            .http_client
            .post(&url)
            .header("x-internal-secret", &self.internal_secret)
            .json(&req)
            .send()
            .await
        {
            tracing::warn!(
                workspace_id = %workspace_id,
                error = %err,
                "failed to push revocation to tunnel relay"
            );
        }
    }

    pub async fn handle_heartbeat(
        &self,
        req: TunnelHeartbeatRequest,
    ) -> anyhow::Result<TunnelHeartbeatResponse> {
        let inactive = TunnelHeartbeatResponse {
            active: false,
            stop_at: None,
            hard_end: None,
        };
        if req.connecting
            && !crate::apps::session::ticket_session_is_live(
                self,
                &req.workspace_id,
                req.editor_session.as_deref(),
            )
            .await?
        {
            return Ok(inactive);
        }
        let now = Utc::now();
        let res = self
            .store
            .heartbeat_extend(
                &req.workspace_id,
                req.generation,
                now,
                self.heartbeat_extension_minutes,
            )
            .await?;
        Ok(match res {
            Some((stop_at, hard_end)) => TunnelHeartbeatResponse {
                active: true,
                stop_at: Some(stop_at),
                hard_end: Some(hard_end),
            },
            None => inactive,
        })
    }

    pub(crate) async fn build_workspace_view(
        &self,
        ws: &WorkspaceRecord,
    ) -> Result<WorkspaceView, ApiError> {
        let host_pubkey = self
            .store
            .get_host_key(&ws.id)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map(|hk| hk.host_pubkey)
            .unwrap_or_default();

        let catalog_digest = self
            .catalog
            .get(&ws.env_id)
            .map(|e| e.image.clone())
            .unwrap_or_else(|| ws.pinned_digest.clone());
        let image_drift = catalog_digest != ws.pinned_digest;

        let status = match ws.desired_state {
            WorkspaceDesiredState::Deleted => WorkspaceRuntimeStatus::Stopped,
            WorkspaceDesiredState::Stopped => self
                .runtime
                .inspect_status(ws)
                .await
                .map(|r| {
                    if r.status == WorkspaceRuntimeStatus::Running {
                        WorkspaceRuntimeStatus::Stopping
                    } else {
                        WorkspaceRuntimeStatus::Stopped
                    }
                })
                .unwrap_or(WorkspaceRuntimeStatus::Stopped),
            WorkspaceDesiredState::Running => self
                .runtime
                .inspect_status(ws)
                .await
                .map(|r| r.status)
                .unwrap_or(WorkspaceRuntimeStatus::Pending),
        };

        Ok(WorkspaceView {
            id: ws.id.clone(),
            name: ws.slug.clone(),
            env_id: ws.env_id.clone(),
            namespace: ws.namespace.clone(),
            owner_id: ws.owner_id.clone(),
            owner_upn: ws.owner_upn.clone(),
            pinned_digest: ws.pinned_digest.clone(),
            catalog_digest,
            image_drift,
            generation: ws.generation,
            desired_state: ws.desired_state,
            status,
            host_alias: workspace_host_alias(&ws.id),
            host_public_key: host_pubkey,
            ssh_principal: workspace_ssh_principal(&ws.id, ws.generation),
            repo_url: ws.repo_url.clone(),
            started_at: ws.started_at,
            stop_at: ws.stop_at,
            hard_end: ws.hard_end,
            created_at: ws.created_at,
            app_id: ws.app_id.clone(),
            held_until: ws.held_until,
        })
    }

    pub(crate) async fn record_audit(
        &self,
        actor_id: &str,
        actor_upn: &str,
        workspace_id: Option<&str>,
        action: &str,
        allowed: bool,
        detail: serde_json::Value,
    ) {
        let ev = AuditEventRecord::new(
            actor_id,
            actor_upn,
            workspace_id.map(ToOwned::to_owned),
            action,
            allowed,
            detail,
        );
        if let Err(err) = self.store.record_audit(ev).await {
            tracing::warn!(error = %err, action = %action, "failed to record audit event");
        }
    }
}

pub fn api_router(state: ApiState) -> Router {
    let router = Router::new()
        .route(routes::WHOAMI, get(whoami_handler))
        .route(routes::ENVS, get(env_list_handler))
        .route("/api/v1/envs/{sbu}/{name}", get(env_show_handler))
        .route("/api/v1/envs/{sbu}/{name}/check", get(env_check_handler))
        .route(
            routes::WORKSPACES,
            get(workspace_list_handler).post(workspace_up_handler),
        )
        .route(
            "/api/v1/workspaces/{id_or_name}",
            get(workspace_show_handler).delete(workspace_delete_handler),
        )
        .route(
            "/api/v1/workspaces/{id_or_name}/extend",
            post(workspace_extend_handler),
        )
        .route(
            "/api/v1/workspaces/{id_or_name}/stop",
            post(workspace_stop_handler),
        )
        .route(
            "/api/v1/workspaces/{id_or_name}/ssh-cert",
            post(workspace_ssh_cert_handler),
        )
        .route(
            "/api/v1/workspaces/{id_or_name}/tunnel-ticket",
            post(workspace_tunnel_ticket_handler),
        )
        .route(routes::WORKSPACE_UPGRADE, post(workspace_upgrade_handler));
    let mut router = crate::apps::routes::user_routes(router)
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate,
        ))
        // A browser signs in to this origin with Kerberos by itself, so a page elsewhere
        // must not be able to send it a change.
        .route_layer(axum::middleware::from_fn(reject_origin))
        .route(routes::HEALTHZ, get(healthz_handler))
        .route(routes::POD_STATUS, get(pod_status_handler))
        .route(routes::POD_EXTEND, post(pod_extend_handler))
        .route(routes::POD_STOP, post(pod_stop_handler))
        .route("/api/v1/pod/skills/{ns}/{name}", get(pod_skill_handler))
        .route(routes::INTERNAL_HEARTBEAT, post(internal_heartbeat_handler));
    router = crate::apps::routes::pod_routes(router);
    // Deployers and the gateway proxy hold their own secrets; app origins reach the
    // callback and logout without any.
    router = crate::apps::deployer_api::routes(router);
    router = crate::apps::gateway::public_routes(router);
    router = router.merge(crate::apps::portal::routes(state.clone()));
    router.with_state(state)
}

async fn healthz_handler() -> impl IntoResponse {
    Json(agent_devbox_protocol::Envelope::ok(
        json!({ "status": "ok", "role": "api" }),
    ))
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

pub(crate) fn map_store_err(err: StoreError) -> ApiError {
    match err {
        StoreError::NotFound => ApiError::not_found("workspace not found"),
        StoreError::Conflict(msg) => ApiError::conflict(msg),
        StoreError::QuotaExceeded(msg) => ApiError::new(ErrorCode::QuotaExceeded, msg),
        other => ApiError::internal(other.to_string()),
    }
}

/// The caller's workspace named by ID or name.
async fn owned_workspace(
    state: &ApiState,
    caller: &CallerIdentity,
    id_or_name: &str,
) -> Result<WorkspaceRecord, ApiError> {
    state
        .store
        .get_workspace_for_owner(&caller.principal_id, id_or_name)
        .await
        .map_err(map_store_err)?
        .ok_or_else(|| ApiError::not_found(format!("workspace `{id_or_name}` not found")))
}

/// The caller's running workspace, after checking that they still pass its environment's
/// access rule. Never starts a stopped one.
async fn owned_running_workspace<'a>(
    state: &'a ApiState,
    caller: &CallerIdentity,
    id_or_name: &str,
) -> Result<(WorkspaceRecord, &'a EnvSpec), ApiError> {
    let ws = owned_workspace(state, caller, id_or_name).await?;
    let env = state
        .catalog
        .get(&ws.env_id)
        .ok_or_else(|| ApiError::not_found("workspace environment no longer in catalog"))?;
    check_env_access_or_err(state, caller, env).await?;
    if ws.desired_state != WorkspaceDesiredState::Running {
        return Err(not_running(&ws, "workspace is stopped"));
    }
    Ok((ws, env))
}

fn not_running(ws: &WorkspaceRecord, message: &str) -> ApiError {
    ApiError::new(ErrorCode::WorkspaceStopped, message)
        .with_hint(format!("Run: agent-devbox open {}", ws.slug))
}

/// Starts the workspace's pod at its current generation. An empty `host_key` keeps the one
/// its Secret already holds.
async fn start_pod(
    state: &ApiState,
    env: &EnvSpec,
    ws: &WorkspaceRecord,
    host_key: &str,
) -> Result<(), ApiError> {
    // No expiry: a stop or a new generation revokes it.
    let token = sign_token(
        &state.jwt_secret,
        POD_TOKEN,
        None,
        PodClaims {
            ws_id: ws.id.clone(),
            generation: ws.generation,
        },
    )?;
    state
        .runtime
        .ensure_running(ws, env, host_key, state.ssh_ca.public_key_openssh(), &token)
        .await
        .map(|_| ())
        .map_err(|e| ApiError::runtime(e.to_string()))
}

async fn whoami_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
) -> ApiResult<WhoamiResponse> {
    let quota = state
        .store
        .quota_for_owner(
            &caller.principal_id,
            state.max_running_per_user,
            state.max_total_per_user,
        )
        .await
        .map_err(map_store_err)?;

    ok_json(WhoamiResponse {
        principal_id: caller.principal_id,
        upn: caller.upn,
        display_name: caller.display_name,
        directory: caller.directory,
        groups: caller.groups,
        quota,
        checked_at: Utc::now(),
    })
}

async fn env_list_handler(State(state): State<ApiState>) -> ApiResult<EnvListResponse> {
    let envs = state.catalog.envs.iter().map(EnvSummary::from).collect();
    ok_json(EnvListResponse { envs })
}

async fn env_show_handler(
    State(state): State<ApiState>,
    Path((sbu, name)): Path<(String, String)>,
) -> ApiResult<EnvShowResponse> {
    let env_id = format!("{sbu}/{name}");
    let env = state
        .catalog
        .get(&env_id)
        .ok_or_else(|| ApiError::not_found(format!("environment `{env_id}` not found")))?;
    ok_json(EnvShowResponse { env: env.clone() })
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
            None,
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

async fn workspace_up_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Json(req): Json<WorkspaceUpRequest>,
) -> ApiResult<WorkspaceUpResponse> {
    if !is_valid_workspace_name(&req.name) {
        return Err(ApiError::invalid_input(format!(
            "invalid workspace name `{}` (use 1-32 lowercase letters, digits, or hyphens)",
            req.name
        )));
    }
    let env = state
        .catalog
        .get(&req.env_id)
        .ok_or_else(|| ApiError::not_found(format!("environment `{}` not found", req.env_id)))?;

    if let Err(err) = check_env_access_or_err(&state, &caller, env).await {
        state
            .record_audit(
                &caller.principal_id,
                &caller.upn,
                None,
                "ws.up",
                false,
                json!({ "env_id": env.id, "name": req.name, "reason": err.message }),
            )
            .await;
        return Err(err);
    }

    let existing = state
        .store
        .get_workspace_for_owner(&caller.principal_id, &req.name)
        .await
        .map_err(map_store_err)?;
    let (ws, created) = bring_up_workspace(
        &state,
        &caller,
        env,
        &req.name,
        req.repo_url,
        None,
        existing,
    )
    .await?;
    let view = state.build_workspace_view(&ws).await?;
    ok_json(WorkspaceUpResponse {
        workspace: view,
        created,
    })
}

/// Returns a running workspace: `existing` as is or woken, or a new one named `name`
/// (linked to `app_id`) under the owner's quota, lease and a fresh host key.
pub(crate) async fn bring_up_workspace(
    state: &ApiState,
    caller: &CallerIdentity,
    env: &EnvSpec,
    name: &str,
    repo_url: Option<String>,
    app_id: Option<&str>,
    existing: Option<WorkspaceRecord>,
) -> Result<(WorkspaceRecord, bool), ApiError> {
    // Existing workspace: idempotently return if running, or wake if stopped.
    if let Some(existing) = existing {
        if existing.is_held() {
            return Err(ApiError::conflict(format!(
                "workspace `{}` is held because its disk may contain unsaved work",
                existing.slug
            ))
            .with_hint("An administrator can return or discard a held disk.")
            .with_details(json!({
                "reason": agent_devbox_protocol::reasons::WORKSPACE_HELD,
                "workspace_id": existing.id,
                "held_until": existing.held_until,
            })));
        }
        if existing.env_id != env.id {
            return Err(ApiError::conflict(format!(
                "workspace `{}` already exists with env `{}` (requested `{}`)",
                name, existing.env_id, env.id
            )));
        }

        let running = existing.desired_state == WorkspaceDesiredState::Running;
        // Kubernetes is the truth: a `running` record without a pod is started again, unless
        // another request may still be starting it.
        let lost = running
            && existing.started_at < Some(Utc::now() - chrono::Duration::seconds(START_GRACE_SECS))
            && state
                .runtime
                .inspect_status(&existing)
                .await
                .map_err(|e| ApiError::runtime(e.to_string()))?
                .status
                == WorkspaceRuntimeStatus::Stopped;
        let ws = if running && !lost {
            existing
        } else {
            let lease = compute_initial_lease(
                Utc::now(),
                env.runtime.default_lease_minutes,
                env.runtime.max_lease_minutes,
            );
            // Its Secret may be gone too, and with it the only copy of the host key.
            let host_key = match lost {
                true => {
                    Some(generate_host_keypair().map_err(|e| ApiError::internal(e.to_string()))?)
                }
                false => None,
            };
            let (private, public) = host_key.unzip();
            let (woke, ours) = state
                .store
                .set_workspace_running(
                    &existing,
                    lease,
                    public.as_deref(),
                    state.max_running_per_user,
                )
                .await
                .map_err(map_store_err)?;
            if !ours {
                return Ok((woke, false));
            }
            let started = start_pod(state, env, &woke, &private.unwrap_or_default()).await;
            if let Err(err) = started {
                if let Err(stop) = stop_workspace(state, &woke, "start failed", None).await {
                    tracing::warn!(workspace_id = %woke.id, error = %stop.message, "could not stop a workspace that failed to start");
                }
                return Err(err);
            }
            woke
        };

        state
            .record_audit(
                &caller.principal_id,
                &caller.upn,
                Some(&ws.id),
                "ws.up",
                true,
                json!({ "env_id": env.id, "name": ws.slug, "created": false, "generation": ws.generation }),
            )
            .await;

        return Ok((ws, false));
    }

    // Create brand-new workspace with per-workspace ed25519 host keypair.
    let ws_id = generate_workspace_id();
    let (host_priv_pem, host_pub_line) =
        generate_host_keypair().map_err(|e| ApiError::internal(e.to_string()))?;
    let lease = compute_initial_lease(
        Utc::now(),
        env.runtime.default_lease_minutes,
        env.runtime.max_lease_minutes,
    );

    let ws = state
        .store
        .create_workspace_with_quota(
            NewWorkspaceInput {
                id: ws_id.clone(),
                slug: name.to_string(),
                owner_id: caller.principal_id.clone(),
                owner_upn: caller.upn.clone(),
                env_id: env.id.clone(),
                namespace: env.namespace.clone(),
                pinned_digest: env.image.clone(),
                repo_provider_id: None,
                repo_url,
                lease,
                host_pubkey: host_pub_line,
                secret_name: k8s_secret_name(&ws_id),
                app_id: app_id.map(ToOwned::to_owned),
            },
            state.max_running_per_user,
            state.max_total_per_user,
        )
        .await
        .map_err(|err| {
            tracing::debug!(owner_id = %caller.principal_id, error = %err, "workspace creation rejected");
            map_store_err(err)
        })?;

    if let Err(err) = start_pod(state, env, &ws, &host_priv_pem).await {
        // Leave no claim without a record: nothing would ever delete it.
        let cleaned = match state.runtime.delete_workspace(&ws).await {
            Ok(()) => state.store.set_workspace_deleted(&ws.id).await,
            Err(delete) => {
                tracing::warn!(workspace_id = %ws.id, error = %delete, "could not clean up a workspace that failed to start; it stays, stopped");
                state.store.set_workspace_stopped(&ws, ws.disk_state).await
            }
        };
        if let Err(store) = cleaned {
            tracing::warn!(workspace_id = %ws.id, error = %store, "could not record a workspace that failed to start");
        }
        return Err(err);
    }

    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            Some(&ws.id),
            "ws.up",
            true,
            json!({ "env_id": env.id, "name": ws.slug, "created": true, "generation": ws.generation }),
        )
        .await;

    Ok((ws, true))
}

async fn workspace_list_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
) -> ApiResult<WorkspaceListResponse> {
    let records = state
        .store
        .list_workspaces_for_owner(&caller.principal_id)
        .await
        .map_err(map_store_err)?;

    let mut workspaces = Vec::with_capacity(records.len());
    for ws in &records {
        workspaces.push(state.build_workspace_view(ws).await?);
    }

    let quota = state
        .store
        .quota_for_owner(
            &caller.principal_id,
            state.max_running_per_user,
            state.max_total_per_user,
        )
        .await
        .map_err(map_store_err)?;

    ok_json(WorkspaceListResponse { workspaces, quota })
}

async fn workspace_show_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id_or_name): Path<String>,
) -> ApiResult<WorkspaceView> {
    let ws = owned_workspace(&state, &caller, &id_or_name).await?;
    ok_json(state.build_workspace_view(&ws).await?)
}

async fn workspace_upgrade_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
) -> ApiResult<agent_devbox_protocol::WorkspaceUpgradeResponse> {
    let old = owned_workspace(&state, &caller, &key).await?;
    let env = state
        .catalog
        .get(&old.env_id)
        .ok_or_else(|| ApiError::not_found("environment removed"))?;
    check_env_access_or_err(&state, &caller, env).await?;
    if old.namespace != env.namespace {
        return Err(ApiError::conflict(
            "upgrades cannot move PVCs between namespaces",
        ));
    }
    let live = state
        .runtime
        .inspect_status(&old)
        .await
        .map_err(|e| ApiError::runtime(e.to_string()))?;
    let restart = match (old.desired_state, live.status) {
        (WorkspaceDesiredState::Running, WorkspaceRuntimeStatus::Running) => true,
        (WorkspaceDesiredState::Stopped, WorkspaceRuntimeStatus::Stopped) => false,
        _ => {
            return Err(ApiError::conflict(
                "workspace must be running or fully stopped to upgrade",
            ))
        }
    };
    let ws = state
        .store
        .upgrade_workspace(&old, &env.image)
        .await
        .map_err(map_store_err)?;
    state
        .notify_tunnel_revoke(&ws.id, "workspace upgraded")
        .await;
    let result = async {
        if restart {
            state
                .runtime
                .drain(&ws)
                .await
                .map_err(|e| ApiError::runtime(e.to_string()))?;
            let current = state
                .store
                .get_workspace_by_id(&ws.id)
                .await
                .map_err(map_store_err)?;
            if !current.is_some_and(|row| {
                row.desired_state == WorkspaceDesiredState::Running
                    && row.generation == ws.generation
            }) {
                return Err(ApiError::conflict("workspace changed during upgrade"));
            }
            start_pod(&state, env, &ws, "").await?;
        }
        Ok(())
    }
    .await;
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            Some(&ws.id),
            "ws.upgrade",
            result.is_ok(),
            json!({
                "previous_digest": old.pinned_digest,
                "digest": ws.pinned_digest,
                "generation": ws.generation
            }),
        )
        .await;
    if let Err(err) = result {
        if err.code != ErrorCode::Conflict {
            if let Err(stop) = stop_workspace(&state, &ws, "upgrade failed", None).await {
                tracing::warn!(workspace_id = %ws.id, error = %stop.message, "could not stop a workspace whose upgrade failed");
            }
        }
        return Err(err);
    }
    ok_json(agent_devbox_protocol::WorkspaceUpgradeResponse {
        workspace: state.build_workspace_view(&ws).await?,
        previous_digest: old.pinned_digest,
    })
}

async fn workspace_extend_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id_or_name): Path<String>,
    Json(req): Json<WorkspaceExtendRequest>,
) -> ApiResult<WorkspaceView> {
    let (ws, env) = owned_running_workspace(&state, &caller, &id_or_name).await?;
    let now = Utc::now();
    let requested = req.minutes.unwrap_or(env.runtime.default_lease_minutes);
    let cur_stop = ws.stop_at.unwrap_or(now);
    let cur_hard = ws.hard_end.unwrap_or(now);
    let (new_stop, new_hard) = compute_explicit_extend(
        now,
        cur_stop,
        cur_hard,
        requested,
        env.runtime.max_lease_minutes,
    );
    let updated = state
        .store
        .update_lease(&ws.id, new_stop, new_hard)
        .await
        .map_err(map_store_err)?;

    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            Some(&ws.id),
            "ws.extend",
            true,
            json!({ "stop_at": new_stop, "hard_end": new_hard }),
        )
        .await;

    ok_json(state.build_workspace_view(&updated).await?)
}

async fn workspace_stop_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id_or_name): Path<String>,
) -> ApiResult<WorkspaceView> {
    let ws = owned_workspace(&state, &caller, &id_or_name).await?;

    let stopped = stop_workspace(&state, &ws, "workspace stopped", None).await?;
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            Some(&ws.id),
            "ws.stop",
            true,
            json!({}),
        )
        .await;

    ok_json(state.build_workspace_view(&stopped).await?)
}

async fn workspace_delete_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id_or_name): Path<String>,
) -> ApiResult<WorkspaceDeleteResponse> {
    let ws = owned_workspace(&state, &caller, &id_or_name).await?;

    let response =
        crate::apps::disks::delete_workspace(&state, &ws, &caller.principal_id, &caller.upn)
            .await?;
    ok_json(response)
}

async fn workspace_ssh_cert_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id_or_name): Path<String>,
    headers: HeaderMap,
    Json(req): Json<SshCertRequest>,
) -> ApiResult<SshCertResponse> {
    let (ws, _) = owned_running_workspace(&state, &caller, &id_or_name).await?;
    crate::apps::session::require_writer_session(&state, &ws, &headers).await?;

    let signed = state
        .ssh_ca
        .sign_user_cert(
            &req.public_key,
            &ws.id,
            ws.generation,
            DEFAULT_USER_CERT_TTL_SECS,
        )
        .map_err(|e| ApiError::invalid_input(e.to_string()))?;

    let host_pubkey = state
        .store
        .get_host_key(&ws.id)
        .await
        .map_err(map_store_err)?
        .map(|hk| hk.host_pubkey)
        .unwrap_or_default();

    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            Some(&ws.id),
            "ws.ssh_cert",
            true,
            json!({ "principal": signed.principal, "generation": ws.generation }),
        )
        .await;

    ok_json(SshCertResponse {
        certificate: signed.certificate,
        principal: signed.principal,
        host_alias: workspace_host_alias(&ws.id),
        host_public_key: host_pubkey,
        workspace_id: ws.id,
        generation: ws.generation,
        expires_at: signed.expires_at,
    })
}

async fn workspace_tunnel_ticket_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id_or_name): Path<String>,
    headers: HeaderMap,
) -> ApiResult<TunnelTicketResponse> {
    let (ws, _) = owned_running_workspace(&state, &caller, &id_or_name).await?;
    let inspect = state
        .runtime
        .inspect_status(&ws)
        .await
        .map_err(|e| ApiError::runtime(e.to_string()))?;

    let pod_addr = inspect
        .pod_addr
        .filter(|_| inspect.status == WorkspaceRuntimeStatus::Running)
        .ok_or_else(|| not_running(&ws, "workspace pod is not ready"))?;
    let editor_session =
        crate::apps::session::require_writer_session(&state, &ws, &headers).await?;

    let expires_at = Utc::now() + chrono::Duration::seconds(TUNNEL_TICKET_TTL_SECS);
    let ticket = sign_token(
        &state.ticket_secret,
        TUNNEL_TICKET,
        Some(expires_at),
        TicketClaims {
            ws_id: ws.id.clone(),
            generation: ws.generation,
            pod_addr: pod_addr.to_string(),
            editor_session,
        },
    )?;

    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            Some(&ws.id),
            "ws.tunnel_ticket",
            true,
            json!({ "generation": ws.generation, "expires_at": expires_at }),
        )
        .await;

    ok_json(TunnelTicketResponse {
        ticket,
        tunnel_ws_url: state.tunnel_public_ws_url.clone(),
        workspace_id: ws.id,
        generation: ws.generation,
        expires_at,
    })
}

// ---------------------------------------------------------------------------
// In-pod endpoints (`workspace-ctl` & `pod-init`)
// ---------------------------------------------------------------------------

pub(crate) async fn require_pod_workspace(
    state: &ApiState,
    headers: &HeaderMap,
) -> Result<WorkspaceRecord, ApiError> {
    let token = extract_bearer_token(headers)
        .ok_or_else(|| ApiError::unauthorized("missing pod workspace bearer token"))?;
    let claims: PodClaims = verify_token(&state.jwt_secret, POD_TOKEN, token)
        .ok_or_else(|| ApiError::unauthorized("invalid pod workspace token"))?
        .body;
    let ws = state
        .store
        .get_workspace_by_id(&claims.ws_id)
        .await
        .map_err(map_store_err)?
        .ok_or_else(|| ApiError::unauthorized("workspace not found"))?;
    if ws.desired_state != WorkspaceDesiredState::Running || ws.generation != claims.generation {
        return Err(ApiError::unauthorized(
            "pod workspace token has been revoked",
        ));
    }
    Ok(ws)
}

async fn pod_status_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> ApiResult<WorkspaceView> {
    let ws = require_pod_workspace(&state, &headers).await?;
    ok_json(state.build_workspace_view(&ws).await?)
}

async fn pod_extend_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(req): Json<WorkspaceExtendRequest>,
) -> ApiResult<WorkspaceView> {
    let ws = require_pod_workspace(&state, &headers).await?;
    let env = state
        .catalog
        .get(&ws.env_id)
        .ok_or_else(|| ApiError::not_found("workspace environment no longer in catalog"))?;
    let now = Utc::now();
    let requested = req.minutes.unwrap_or(env.runtime.default_lease_minutes);
    let (new_stop, new_hard) = compute_explicit_extend(
        now,
        ws.stop_at.unwrap_or(now),
        ws.hard_end.unwrap_or(now),
        requested,
        env.runtime.max_lease_minutes,
    );
    let updated = state
        .store
        .update_lease(&ws.id, new_stop, new_hard)
        .await
        .map_err(map_store_err)?;
    ok_json(state.build_workspace_view(&updated).await?)
}

async fn pod_stop_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    report: Option<Json<PodStopRequest>>,
) -> ApiResult<WorkspaceView> {
    let ws = require_pod_workspace(&state, &headers).await?;
    let report = report.map(|Json(r)| r).unwrap_or_default();
    let stopped = stop_from_pod(&state, &ws, "pod requested stop", report).await?;
    ok_json(state.build_workspace_view(&stopped).await?)
}

async fn pod_skill_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path((ns, name)): Path<(String, String)>,
) -> Response {
    let ws = match require_pod_workspace(&state, &headers).await {
        Ok(w) => w,
        Err(e) => return e.into_response(),
    };
    let Some(env) = state.catalog.get(&ws.env_id) else {
        return ApiError::not_found("workspace environment not found").into_response();
    };
    let skill_id = format!("{ns}/{name}");
    // Strictly allow only skills pinned in this workspace's environment.
    let Some(skill_ref) = env.skills.install.iter().find(|s| s.id == skill_id) else {
        return ApiError::access_denied(format!(
            "skill `{skill_id}` is not pinned for environment `{}`",
            env.id
        ))
        .into_response();
    };

    match state.skills.get(&skill_ref.id, &skill_ref.digest).await {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/zip")
            .header("x-skill-digest", &skill_ref.digest)
            .body(Body::from(bytes))
            .unwrap_or_else(|_| {
                ApiError::internal("failed to build skill response").into_response()
            }),
        Err(SkillError::NotFound(id)) => {
            ApiError::not_found(format!("skill `{id}` not cached")).into_response()
        }
        Err(err) => ApiError::internal(err.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Internal tunnel -> API heartbeat endpoint
// ---------------------------------------------------------------------------

async fn internal_heartbeat_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(req): Json<TunnelHeartbeatRequest>,
) -> ApiResult<TunnelHeartbeatResponse> {
    verify_internal_secret(&headers, &state.internal_secret)?;
    let resp = state
        .handle_heartbeat(req)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    ok_json(resp)
}
