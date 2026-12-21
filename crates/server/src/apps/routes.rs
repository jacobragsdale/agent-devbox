//! HTTP handlers for managed applications.
//!
//! Builder routes use the same authentication as the workspace routes. Only an app's
//! owner can see or act on it here; anyone else gets `not_found`, so app IDs and slugs do
//! not leak. Pod routes use the workspace token.

use agent_devbox_protocol::{
    app_routes, is_valid_slug, is_valid_workspace_name, reasons, AppCreateRequest,
    AppCreateResponse, AppHistoryResponse, AppListResponse, AppOpenRequest, AppOpenResponse,
    AppRestoreRequest, AppRestoreResponse, AppState, AppStatus, CheckpointView, HeldListResponse,
    HeldReleaseRequest, PodAppContext, PodStopRequest, SaveRequest, SaveResponse, SourceFile,
    SourceSnapshot, WorkspaceDesiredState, WorkspaceView, DRAFT_BRANCH,
};
use agent_devbox_source::{CommitSpec, ProvisionRepo, RefAdvance, Signature, TreeSource};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api_routes::{
    bring_up_workspace, check_env_access_or_err, map_store_err, require_pod_workspace, ApiState,
};
use crate::apps::disks::{held_view, release_held};
use crate::apps::overview::{app_summary, build_app_status, release_overview};
use crate::apps::save::{
    digest_of_files, frozen_files_for_app, in_draft_history, process_failpoint, read_commit_files,
    recover_app_operations, restore_app, save_for_workspace,
};
use crate::apps::session::{
    clear_writer_session, extend_for_activity, issued_for, new_session_id, same_session,
    session_expiry,
};
use crate::apps::store::{
    op_kinds, slug_reservation_key, AppRecord, EditorSessionRecord, NewOperation, OperationRecord,
    DATA_MODE_SYNTHETIC,
};
use crate::apps::templates::{TemplateVars, DEFAULT_TEMPLATE};
use crate::apps::{
    app_store_err, decode_json, error_from_json, now_seconds, source_err, validate_request_id,
    OperationState,
};
use crate::auth::CallerIdentity;
use crate::error::{ok_json, ApiError, ApiResult};
use crate::store::{generate_workspace_id, StoreError};

/// A save carries up to `MAX_SAVE_TOTAL_BYTES` of file content, base64-encoded in JSON.
const SAVE_BODY_LIMIT: usize = 24 * 1024 * 1024;
const MAX_NAME_CHARS: usize = 80;
const MAX_PURPOSE_CHARS: usize = 500;
const DEFAULT_HISTORY: usize = 50;
const MAX_HISTORY: usize = 200;
/// Workspace names are at most 32 characters and an app's workspace is named after its
/// slug, so slugs are held to the same limit.
const MAX_SLUG_LEN: usize = 32;

/// Builder routes. Registered before the authentication layer.
pub fn user_routes(router: Router<ApiState>) -> Router<ApiState> {
    let router = crate::apps::releases::user_routes(router);
    let router = crate::apps::access::user_routes(router);
    let router = crate::apps::confirm::user_routes(router);
    let router = crate::apps::admin::user_routes(router);
    let router = crate::apps::gateway::user_routes(router);
    router
        .route(
            app_routes::APPS,
            get(list_apps_handler).post(create_app_handler),
        )
        .route(app_routes::APP, get(app_status_handler))
        .route(app_routes::APP_OPEN, post(app_open_handler))
        .route(app_routes::APP_STOP, post(app_stop_handler))
        .route(app_routes::APP_HISTORY, get(app_history_handler))
        .route(app_routes::APP_RESTORE, post(app_restore_handler))
        .route(app_routes::ADMIN_HELD, get(admin_held_list_handler))
        .route(
            app_routes::ADMIN_HELD_RELEASE,
            post(admin_held_release_handler),
        )
}

/// In-pod helper routes (workspace token). Registered after the authentication layer.
pub fn pod_routes(router: Router<ApiState>) -> Router<ApiState> {
    router
        .route(app_routes::POD_APP, get(pod_app_handler))
        .route(app_routes::POD_APP_SOURCE, get(pod_app_source_handler))
        .route(
            app_routes::POD_APP_SAVE,
            post(pod_app_save_handler).layer(DefaultBodyLimit::max(SAVE_BODY_LIMIT)),
        )
}

fn app_not_found(key: &str) -> ApiError {
    ApiError::not_found(format!("app `{key}` not found"))
}

/// The app named by `key` (ID or slug) when `caller` owns it.
pub async fn load_owned_app(
    state: &ApiState,
    caller: &CallerIdentity,
    key: &str,
) -> Result<AppRecord, ApiError> {
    state
        .apps
        .get_app(key)
        .await
        .map_err(app_store_err)?
        .filter(|app| app.owner_id == caller.principal_id)
        .ok_or_else(|| app_not_found(key))
}

// ---------------------------------------------------------------------------------------
// Create
// ---------------------------------------------------------------------------------------

/// Inputs of an app create, persisted before any source-host call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateOpInput {
    pub app_id: String,
    pub slug: String,
    pub name: String,
    pub purpose: String,
    pub env_id: String,
    pub sbu: String,
    pub template: String,
    pub template_version: String,
    pub owner_name: String,
    pub owner_upn: String,
    pub timestamp: DateTime<Utc>,
}

fn validate_text(
    field: &str,
    value: &str,
    max: usize,
    allow_newlines: bool,
) -> Result<(), ApiError> {
    if value.chars().count() > max {
        return Err(ApiError::invalid_input(format!(
            "{field} is longer than {max} characters"
        )));
    }
    if value
        .chars()
        .any(|c| c.is_control() && !(allow_newlines && (c == '\n' || c == '\t')))
    {
        return Err(ApiError::invalid_input(format!(
            "{field} contains control characters"
        )));
    }
    Ok(())
}

fn valid_app_slug(slug: &str) -> bool {
    is_valid_slug(slug) && is_valid_workspace_name(slug) && slug.len() <= MAX_SLUG_LEN
}

/// A slug derived from a name: lowercase ASCII letters and digits joined by single
/// hyphens, at most 32 characters.
pub fn derive_slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let mut out: String = out.chars().take(MAX_SLUG_LEN).collect();
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "app".into()
    } else {
        out
    }
}

fn slug_candidate(base: &str, n: usize) -> String {
    if n == 1 {
        return base.to_string();
    }
    let suffix = format!("-{n}");
    let keep = MAX_SLUG_LEN - suffix.len();
    let head: String = base.chars().take(keep).collect();
    format!("{}{suffix}", head.trim_end_matches('-'))
}

async fn create_app_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Json(req): Json<AppCreateRequest>,
) -> ApiResult<AppCreateResponse> {
    ok_json(create_app(&state, &caller, req).await?)
}

/// `POST /api/v1/apps`. Idempotent on `request_id`: a retry after any crash point returns
/// the same app, and never a second repository or first commit.
pub async fn create_app(
    state: &ApiState,
    caller: &CallerIdentity,
    req: AppCreateRequest,
) -> Result<AppCreateResponse, ApiError> {
    validate_request_id(&req.request_id)?;
    if let Some(op) = state
        .apps
        .get_operation(&caller.principal_id, op_kinds::APP_CREATE, &req.request_id)
        .await
        .map_err(app_store_err)?
    {
        return resume_create(state, caller, op).await;
    }

    let name = req.name.trim();
    if name.is_empty() {
        return Err(ApiError::invalid_input("name is required"));
    }
    validate_text("name", name, MAX_NAME_CHARS, false)?;
    let purpose = req.purpose.trim();
    validate_text("purpose", purpose, MAX_PURPOSE_CHARS, true)?;
    let env = state
        .catalog
        .get(&req.env_id)
        .ok_or_else(|| ApiError::not_found(format!("environment `{}` not found", req.env_id)))?;
    if let Err(err) = check_env_access_or_err(state, caller, env).await {
        state
            .record_audit(
                &caller.principal_id,
                &caller.upn,
                None,
                "app.create",
                false,
                json!({ "env_id": env.id, "name": name, "reason": err.message }),
            )
            .await;
        return Err(err);
    }
    if state.templates.is_empty() {
        return Err(ApiError::new(
            agent_devbox_protocol::ErrorCode::SetupRequired,
            state
                .templates
                .problem()
                .unwrap_or("no templates are installed")
                .to_string(),
        )
        .with_hint("An administrator must install the app templates (--templates-dir)."));
    }
    let template_id = req.template.as_deref().unwrap_or(DEFAULT_TEMPLATE);
    let template = state.templates.latest(template_id).ok_or_else(|| {
        let known: Vec<String> = state.templates.list().map(|t| t.id.clone()).collect();
        ApiError::invalid_input(format!("unknown template `{template_id}`"))
            .with_details(json!({ "templates": known }))
    })?;

    let explicit = req.slug.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(slug) = explicit {
        if !valid_app_slug(slug) {
            return Err(ApiError::invalid_input(format!(
                "invalid slug `{slug}` (use 1-{MAX_SLUG_LEN} lowercase letters, digits or hyphens)"
            )));
        }
    }
    let base = explicit
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| derive_slug(name));
    let attempts = if explicit.is_some() { 1 } else { 50 };

    let app_id = generate_workspace_id();
    let timestamp = now_seconds();
    for n in 1..=attempts {
        let slug = slug_candidate(&base, n);
        if state.apps.slug_taken(&slug).await.map_err(app_store_err)? {
            continue;
        }
        let input = CreateOpInput {
            app_id: app_id.clone(),
            slug: slug.clone(),
            name: name.to_string(),
            purpose: purpose.to_string(),
            env_id: env.id.clone(),
            sbu: env.sbu.clone(),
            template: template.id.clone(),
            template_version: template.version.clone(),
            owner_name: caller.display_name.clone(),
            owner_upn: caller.upn.clone(),
            timestamp,
        };
        let begun = state
            .apps
            .begin_operation(NewOperation {
                actor_id: caller.principal_id.clone(),
                kind: op_kinds::APP_CREATE.into(),
                request_id: req.request_id.clone(),
                app_id: Some(app_id.clone()),
                unique_key: Some(slug_reservation_key(&slug)),
                input: serde_json::to_value(&input)
                    .map_err(|e| ApiError::internal(e.to_string()))?,
            })
            .await;
        match begun {
            Ok((op, _)) => return resume_create(state, caller, op).await,
            // Another create reserved this slug between the check and the insert.
            Err(StoreError::Conflict(_)) => continue,
            Err(err) => return Err(app_store_err(err)),
        }
    }
    Err(
        ApiError::conflict(format!("the slug `{base}` is already taken"))
            .with_hint("Choose another slug; slugs are never reused.")
            .with_details(json!({ "reason": "slug_taken", "slug": base })),
    )
}

async fn resume_create(
    state: &ApiState,
    caller: &CallerIdentity,
    op: OperationRecord,
) -> Result<AppCreateResponse, ApiError> {
    let input: CreateOpInput = decode_json(&op.input, "create input")?;
    match op.state {
        OperationState::Done => {
            let app = state
                .apps
                .get_app(&input.app_id)
                .await
                .map_err(app_store_err)?
                .ok_or_else(|| ApiError::internal("created app is missing"))?;
            let overview = release_overview(state, &app).await?;
            return Ok(AppCreateResponse {
                app: app_summary(&app, &overview),
                created: false,
                draft_commit: app.initial_commit.clone(),
            });
        }
        OperationState::Failed => return Err(error_from_json(op.result.as_ref())),
        OperationState::Pending => {}
    }
    let env = state
        .catalog
        .get(&input.env_id)
        .ok_or_else(|| ApiError::not_found(format!("environment `{}` not found", input.env_id)))?;
    check_env_access_or_err(state, caller, env).await?;
    let template = state
        .templates
        .get(&input.template, &input.template_version)
        .ok_or_else(|| {
            ApiError::new(
                agent_devbox_protocol::ErrorCode::SetupRequired,
                format!(
                    "template `{}` version `{}` is no longer installed",
                    input.template, input.template_version
                ),
            )
        })?;

    let repo = state
        .source
        .provision_repo(&ProvisionRepo {
            app_id: input.app_id.clone(),
            slug: input.slug.clone(),
            description: input.name.clone(),
        })
        .await
        .map_err(source_err)?;
    let stamped = repo
        .properties
        .get(agent_devbox_protocol::stamps::REPO_APP_ID)
        .map(String::as_str);
    if !repo.private || repo.actions_enabled || stamped != Some(input.app_id.as_str()) {
        // Left pending: once the repository is fixed, a retry continues from here.
        return Err(ApiError::internal(format!(
            "repository {} must be private, stamped with this app and have workflows disabled",
            repo.full_name
        ))
        .with_details(json!({
            "private": repo.private,
            "actions_enabled": repo.actions_enabled,
            "stamped_app_id": stamped,
        })));
    }
    state
        .apps
        .record_operation_progress(
            &op.id,
            json!({ "repo_id": repo.id, "repo_full_name": repo.full_name }),
        )
        .await
        .map_err(app_store_err)?;

    let files = template.render(TemplateVars {
        name: &input.name,
        slug: &input.slug,
        purpose: &input.purpose,
    });
    let tree_digest = digest_of_files(&files);
    let message = format!(
        "Create {} from template {} {}",
        input.name, input.template, input.template_version
    );
    let commit = state
        .source
        .create_commit(
            repo.id,
            &CommitSpec {
                parent: None,
                tree: TreeSource::Files(files),
                author: Signature {
                    name: input.owner_name.clone(),
                    email: input.owner_upn.clone(),
                },
                timestamp: input.timestamp,
                message: message.clone(),
            },
        )
        .await
        .map_err(source_err)?;
    state
        .apps
        .record_operation_progress(&op.id, json!({ "commit": commit }))
        .await
        .map_err(app_store_err)?;
    match state
        .source
        .advance_ref(repo.id, DRAFT_BRANCH, None, &commit)
        .await
        .map_err(source_err)?
    {
        RefAdvance::Advanced | RefAdvance::AlreadyAt => {}
        RefAdvance::Conflict { actual } => {
            return Err(ApiError::internal(format!(
                "the new repository {} already has a different `{DRAFT_BRANCH}` branch",
                repo.full_name
            ))
            .with_details(json!({ "actual": actual, "expected": commit })));
        }
    }

    let now = Utc::now();
    let app = AppRecord {
        id: input.app_id.clone(),
        slug: input.slug.clone(),
        name: input.name.clone(),
        purpose: input.purpose.clone(),
        sbu: input.sbu.clone(),
        env_id: input.env_id.clone(),
        owner_id: op.actor_id.clone(),
        owner_upn: input.owner_upn.clone(),
        owner_name: input.owner_name.clone(),
        state: AppState::Active,
        pause_reason: None,
        paused_by_upn: None,
        paused_at: None,
        rollback_prompt: None,
        data_mode: DATA_MODE_SYNTHETIC.into(),
        repo_id: repo.id,
        repo_full_name: repo.full_name.clone(),
        template: input.template.clone(),
        template_version: input.template_version.clone(),
        frozen_paths: template.frozen_paths(),
        initial_commit: commit.clone(),
        draft: crate::apps::DraftPointer {
            commit: commit.clone(),
            tree_digest,
            saved_at: input.timestamp,
            message: Some(message),
        },
        editor_session: None,
        access_revision: 0,
        dev_revision: 0,
        prod_revision: 0,
        created_at: now,
        updated_at: now,
    };
    let app = state
        .apps
        .insert_app(
            app,
            &op.id,
            json!({ "app_id": input.app_id, "draft_commit": commit, "repo_id": repo.id }),
        )
        .await
        .map_err(app_store_err)?;
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            None,
            "app.create",
            true,
            json!({ "app_id": app.id, "slug": app.slug, "repo_id": app.repo_id, "template": app.template, "template_version": app.template_version }),
        )
        .await;
    let overview = release_overview(state, &app).await?;
    Ok(AppCreateResponse {
        app: app_summary(&app, &overview),
        created: true,
        draft_commit: commit,
    })
}

// ---------------------------------------------------------------------------------------
// List, status, history, restore
// ---------------------------------------------------------------------------------------

/// `query` is what the CLI sends; `q` is kept for older clients.
#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    query: Option<String>,
}

async fn list_apps_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Query(query): Query<ListQuery>,
) -> ApiResult<AppListResponse> {
    let q = query
        .query
        .as_deref()
        .or(query.q.as_deref())
        .map(str::trim)
        .filter(|q| !q.is_empty());
    let apps = state
        .apps
        .list_apps_for_owner(&caller.principal_id, q)
        .await
        .map_err(app_store_err)?;
    let mut out = Vec::with_capacity(apps.len());
    for app in &apps {
        let overview = release_overview(&state, app).await?;
        out.push(app_summary(app, &overview));
    }
    ok_json(AppListResponse { apps: out })
}

async fn app_status_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
) -> ApiResult<AppStatus> {
    let app = load_owned_app(&state, &caller, &key).await?;
    ok_json(build_app_status(&state, app).await?)
}

#[derive(Debug, Default, Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    limit: Option<usize>,
}

async fn app_history_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> ApiResult<AppHistoryResponse> {
    let app = load_owned_app(&state, &caller, &key).await?;
    let app = recover_app_operations(&state, app).await?;
    let limit = query.limit.unwrap_or(DEFAULT_HISTORY).clamp(1, MAX_HISTORY);
    let commits = state
        .source
        .list_commits(app.repo_id, DRAFT_BRANCH, limit)
        .await
        .map_err(source_err)?;
    let overview = release_overview(&state, &app).await?;
    let checkpoints = commits
        .into_iter()
        .map(|c| CheckpointView {
            releases: overview
                .releases_by_commit
                .get(&c.id)
                .cloned()
                .unwrap_or_default(),
            commit: c.id,
            message: c.message,
            saved_at: c.timestamp,
            author_upn: c.author.email,
        })
        .collect();
    ok_json(AppHistoryResponse { checkpoints })
}

async fn app_restore_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Json(req): Json<AppRestoreRequest>,
) -> ApiResult<AppRestoreResponse> {
    let app = load_owned_app(&state, &caller, &key).await?;
    let env = state
        .catalog
        .get(&app.env_id)
        .ok_or_else(|| ApiError::not_found("the app's environment is no longer in the catalog"))?;
    check_env_access_or_err(&state, &caller, env).await?;
    ok_json(restore_app(&state, &caller, app, req).await?)
}

// ---------------------------------------------------------------------------------------
// Open and stop
// ---------------------------------------------------------------------------------------

async fn app_open_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    body: Option<Json<AppOpenRequest>>,
) -> ApiResult<AppOpenResponse> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    ok_json(open_app(&state, &caller, &key, req).await?)
}

/// `replaced`: the caller presented a session this server issued for the app, which is no
/// longer the live one, so its chat was taken over (as the tunnel ticket check answers).
fn session_active(app: &AppRecord, session: &EditorSessionRecord, replaced: bool) -> ApiError {
    let reason = if replaced {
        reasons::WRITER_SESSION_REPLACED
    } else {
        reasons::WRITER_SESSION_ACTIVE
    };
    ApiError::conflict(format!(
        "another chat is editing `{}` until {}",
        app.slug,
        session.expires_at.format("%H:%M UTC")
    ))
    .with_hint("Ask whether to take over; taking over disconnects the other chat.")
    .with_details(json!({
        "reason": reason,
        "app_id": app.id,
        "holder_upn": session.holder_upn,
        "expires_at": session.expires_at,
    }))
}

/// `POST /api/v1/apps/{app}/open`: takes or renews the writer session and makes sure the
/// app's workspace is running.
pub async fn open_app(
    state: &ApiState,
    caller: &CallerIdentity,
    key: &str,
    req: AppOpenRequest,
) -> Result<AppOpenResponse, ApiError> {
    let app = load_owned_app(state, caller, key).await?;
    let app = recover_app_operations(state, app).await?;
    let env = state
        .catalog
        .get(&app.env_id)
        .ok_or_else(|| ApiError::not_found("the app's environment is no longer in the catalog"))?;
    if let Err(err) = check_env_access_or_err(state, caller, env).await {
        state
            .record_audit(
                &caller.principal_id,
                &caller.upn,
                None,
                "app.open",
                false,
                json!({ "app_id": app.id, "reason": err.message }),
            )
            .await;
        return Err(err);
    }

    let now = Utc::now();
    let stored = app.editor_session.clone();
    let live = stored.as_ref().filter(|s| s.is_live(now));
    let presented = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let renewing = matches!((live, presented), (Some(s), Some(p)) if same_session(&s.id, p));
    if let Some(session) = live {
        if !renewing && !req.take_over {
            let replaced = presented.is_some_and(|p| issued_for(&state.jwt_secret, &app.id, p));
            return Err(session_active(&app, session, replaced));
        }
    }

    // A held disk never blocks opening: the app gets a fresh workspace.
    let existing = state
        .store
        .get_app_workspace(&app.id)
        .await
        .map_err(map_store_err)?;
    let (ws, workspace_created) =
        bring_up_workspace(state, caller, env, &app.slug, None, Some(&app.id), existing)
            .await
            .map_err(|err| match err.details.as_ref() {
                None if err.code == agent_devbox_protocol::ErrorCode::Conflict => {
                    err.with_hint(format!(
                        "A standalone workspace is already named `{}`; remove or rename it.",
                        app.slug
                    ))
                }
                _ => err,
            })?;

    // The same chat keeps its ID; a chat returning to its own expired session gets it back.
    let session_id = match (&stored, presented) {
        (Some(s), Some(p)) if same_session(&s.id, p) => s.id.clone(),
        _ => new_session_id(&state.jwt_secret, &app.id),
    };
    let record = EditorSessionRecord {
        id: session_id.clone(),
        holder_id: caller.principal_id.clone(),
        holder_upn: caller.upn.clone(),
        expires_at: session_expiry(now),
    };
    let updated = match state
        .apps
        .set_editor_session(
            &app.id,
            stored.as_ref().map(|s| s.id.as_str()),
            Some(record),
        )
        .await
    {
        Ok(app) => app,
        Err(StoreError::Conflict(_)) => {
            // Another chat took the session between the read and the write.
            let current = load_owned_app(state, caller, &app.id).await?;
            return Err(match current.live_session(Utc::now()) {
                Some(session) => session_active(&current, session, false),
                None => ApiError::conflict("the writer session changed; open again"),
            });
        }
        Err(err) => return Err(app_store_err(err)),
    };
    // The old session is invalid from the write above, so it cannot get a new ticket;
    // cutting its connections now leaves the new chat as the only writer.
    let replaced = stored.as_ref().is_some_and(|s| s.id != session_id);
    if replaced {
        state
            .notify_tunnel_revoke(&ws.id, "writer session replaced")
            .await;
    }
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            Some(&ws.id),
            "app.open",
            true,
            json!({
                "app_id": updated.id,
                "take_over": req.take_over && live.is_some() && !renewing,
                "session_replaced": replaced,
                "workspace_created": workspace_created,
            }),
        )
        .await;
    let overview = release_overview(state, &updated).await?;
    let session = updated
        .editor_session
        .as_ref()
        .ok_or_else(|| ApiError::internal("writer session missing after open"))?
        .view();
    Ok(AppOpenResponse {
        app: app_summary(&updated, &overview),
        workspace: state.build_workspace_view(&ws).await?,
        editor_session: session,
        workspace_created,
        draft_commit: updated.draft.commit.clone(),
    })
}

/// `POST /api/v1/apps/{app}/stop`, with an optional `PodStopRequest`: while the workspace
/// runs, a tree digest equal to the saved draft's marks the disk clean, any other digest
/// dirty, as a pod stop does. Once it is stopped a digest is ignored: nothing can then have
/// read the disk, and a clean mark lets the disk be disposed of.
async fn app_stop_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    body: bytes::Bytes,
) -> ApiResult<AppStatus> {
    let stop: PodStopRequest = if body.iter().all(u8::is_ascii_whitespace) {
        PodStopRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::invalid_input(format!("invalid stop request: {e}")))?
    };
    let app = load_owned_app(&state, &caller, &key).await?;
    if let Some(ws) = state
        .store
        .get_app_workspace(&app.id)
        .await
        .map_err(map_store_err)?
    {
        let running = ws.desired_state == WorkspaceDesiredState::Running;
        if running {
            crate::apps::disks::stop_from_pod(&state, &ws, Some(stop)).await?;
        } else if stop.tree_digest.is_some() {
            tracing::info!(workspace_id = %ws.id, "tree digest for a stopped app workspace ignored");
        }
        if running {
            state.notify_tunnel_revoke(&ws.id, "app stopped").await;
            if let Err(err) = state.runtime.scale_to_zero(&ws).await {
                tracing::warn!(workspace_id = %ws.id, error = %err, "scale_to_zero returned error");
            }
        }
    }
    clear_writer_session(&state, &app.id).await?;
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            None,
            "app.stop",
            true,
            json!({ "app_id": app.id }),
        )
        .await;
    let app = load_owned_app(&state, &caller, &app.id).await?;
    ok_json(build_app_status(&state, app).await?)
}

// ---------------------------------------------------------------------------------------
// Pod helper routes
// ---------------------------------------------------------------------------------------

async fn pod_app_record(
    state: &ApiState,
    headers: &HeaderMap,
) -> Result<(crate::store::WorkspaceRecord, AppRecord), ApiError> {
    let ws = require_pod_workspace(state, headers).await?;
    let app_id = ws
        .app_id
        .clone()
        .ok_or_else(|| ApiError::not_found("this workspace does not belong to an app"))?;
    let app = state
        .apps
        .get_app(&app_id)
        .await
        .map_err(app_store_err)?
        .ok_or_else(|| ApiError::not_found("app not found"))?;
    Ok((ws, app))
}

async fn pod_app_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> ApiResult<PodAppContext> {
    let (_, app) = pod_app_record(&state, &headers).await?;
    let app = recover_app_operations(&state, app).await?;
    extend_for_activity(&state, &app.id).await;
    let frozen_files = frozen_files_for_app(&state, &app).await?;
    ok_json(PodAppContext {
        app_id: app.id.clone(),
        slug: app.slug.clone(),
        name: app.name.clone(),
        template: app.template.clone(),
        template_version: app.template_version.clone(),
        draft_commit: app.draft.commit.clone(),
        draft_tree_digest: app.draft.tree_digest.clone(),
        draft_saved_at: Some(app.draft.saved_at),
        frozen_files,
    })
}

#[derive(Debug, Default, Deserialize)]
struct SourceQuery {
    #[serde(default)]
    commit: Option<String>,
}

async fn pod_app_source_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<SourceQuery>,
) -> ApiResult<SourceSnapshot> {
    let (_, app) = pod_app_record(&state, &headers).await?;
    let _busy = crate::apps::io_lock::try_lock(&app.id)?;
    let app = recover_app_operations(&state, app).await?;
    let commit = match query
        .commit
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        Some(commit) if commit == app.draft.commit => commit.to_string(),
        Some(commit) => {
            if !in_draft_history(&state, &app, commit).await? {
                return Err(ApiError::not_found(format!(
                    "commit `{commit}` is not in this app's saved history"
                )));
            }
            commit.to_string()
        }
        None => app.draft.commit.clone(),
    };
    let files = read_commit_files(&state, app.repo_id, &commit).await?;
    let tree_digest = digest_of_files(&files);
    if commit == app.draft.commit {
        crate::apps::save::mark_workspace_synced(&state, &app.id).await;
    }
    ok_json(SourceSnapshot {
        commit,
        tree_digest,
        files: files
            .into_iter()
            .map(|f| SourceFile {
                content_b64: base64::engine::general_purpose::STANDARD.encode(&f.content),
                path: f.path,
                executable: f.executable,
            })
            .collect(),
    })
}

async fn pod_app_save_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(req): Json<SaveRequest>,
) -> ApiResult<SaveResponse> {
    let ws = require_pod_workspace(&state, &headers).await?;
    let failpoint = process_failpoint(&state);
    ok_json(save_for_workspace(&state, &ws, req, &failpoint).await?)
}

// ---------------------------------------------------------------------------------------
// Administrator: held disks
// ---------------------------------------------------------------------------------------

/// Allows members of the configured administrator group, resolved in the audience
/// directory.
pub async fn require_admin(state: &ApiState, caller: &CallerIdentity) -> Result<(), ApiError> {
    let Some(group) = state.app_settings.admin_group.as_deref() else {
        return Err(ApiError::access_denied(
            "no administrator group is configured (--admin-group)",
        ));
    };
    let identity = state
        .directory
        .for_access(caller, state.app_settings.audience_directory, false)
        .await?;
    if identity.enabled && identity.groups.iter().any(|g| g.id == group) {
        Ok(())
    } else {
        Err(ApiError::access_denied("administrators only"))
    }
}

async fn admin_held_list_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
) -> ApiResult<HeldListResponse> {
    require_admin(&state, &caller).await?;
    let held = state
        .store
        .list_held_workspaces(None)
        .await
        .map_err(map_store_err)?
        .iter()
        .filter_map(held_view)
        .collect();
    ok_json(HeldListResponse { held })
}

async fn admin_held_release_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(workspace_id): Path<String>,
    Json(req): Json<HeldReleaseRequest>,
) -> ApiResult<WorkspaceView> {
    require_admin(&state, &caller).await?;
    let ws = release_held(&state, &workspace_id, &req, &caller).await?;
    ok_json(state.build_workspace_view(&ws).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_slugs_are_valid_workspace_names() {
        for (name, slug) in [
            ("Ops Milestones", "ops-milestones"),
            ("  --Q3 / Budget!! ", "q3-budget"),
            ("\u{e9}t\u{e9}", "t"),
            ("!!!", "app"),
        ] {
            assert_eq!(derive_slug(name), slug);
            assert!(valid_app_slug(&derive_slug(name)));
        }
        let long = derive_slug(&"a".repeat(80));
        assert_eq!(long.len(), 32);
        let candidate = slug_candidate(&long, 12);
        assert!(candidate.ends_with("-12") && valid_app_slug(&candidate));
    }
}
