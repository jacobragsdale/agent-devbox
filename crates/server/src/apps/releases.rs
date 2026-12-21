//! Releases: `deploy dev`, build tracking, the dev deployer's import report, promotion and
//! rollback requests, and bringing `main` and the repository stamps in line with prod.
//!
//! A release is built once, by the platform pipeline, and only the dev deployer's report
//! of an imported image makes it `built`. Production only ever serves a digest that a
//! review served first and that the owner confirmed in the browser.

use std::collections::BTreeMap;

use agent_devbox_protocol::{
    app_routes, limits, reasons, stamps, BuildEvidence, BuildStatus, BuiltOutcome,
    ConfirmationKind, ConfirmationRequired, ErrorCode, ReleaseCreateRequest, ReleaseListResponse,
    ReleasePromoteRequest, ReleaseView, RequestedState, RollbackRequest, TargetState,
    RELEASED_BRANCH,
};
use agent_devbox_source::{BuildDispatch, BuildRunState, RefAdvance, SourceError};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api_routes::ApiState;
use crate::apps::confirm::{self, NewConfirmation};
use crate::apps::release_store::{BuildUpdate, NewRelease, ReleaseRecord, TargetRecord};
use crate::apps::routes::load_owned_app;
use crate::apps::save::{in_draft_history, recover_app_operations};
use crate::apps::store::{op_kinds, AppRecord, NewOperation, OperationRecord};
use crate::apps::web::{random_hex, random_lower_alnum, short_commit, short_digest};
use crate::apps::{
    app_store_err, decode_json, ensure_active, ensure_no_restore_pending, ensure_owner_env_access,
    error_from_json, refused, validate_request_id, OperationState, REASON_REQUEST_ID_REUSED,
};
use crate::auth::CallerIdentity;
use crate::error::{ok_json, ApiError, ApiResult};
use crate::store::StoreError;

/// Release IDs are 20 lowercase hex characters: opaque, and valid wherever the pipeline
/// and the deployers use them.
const RELEASE_ID_BYTES: usize = 10;
/// Random part of a review host, so a review URL cannot be guessed from the app.
const HOST_NONCE_LEN: usize = 6;

pub fn user_routes(router: Router<ApiState>) -> Router<ApiState> {
    router
        .route(
            app_routes::APP_RELEASES,
            get(list_handler).post(create_handler),
        )
        .route(app_routes::APP_RELEASE, get(get_handler))
        .route(app_routes::APP_RELEASE_PROMOTE, post(promote_handler))
        .route(app_routes::APP_ROLLBACK, post(rollback_handler))
}

fn target_view(t: &TargetRecord) -> TargetState {
    TargetState {
        requested: t.requested,
        observed: t.observed,
        revision: t.revision,
        url: t.host.as_ref().map(|h| format!("https://{h}")),
        expires_at: t.expires_at,
        observed_at: t.observed_at,
        message: t.message.clone(),
    }
}

pub fn release_view(r: &ReleaseRecord) -> ReleaseView {
    ReleaseView {
        app_id: r.app_id.clone(),
        number: r.number,
        release_id: r.release_id.clone(),
        source_commit: r.source_commit.clone(),
        build: r.build,
        build_run_id: r.build_run_id,
        build_message: r.build_message.clone(),
        image_digest: r.image_digest.clone(),
        dev: target_view(&r.dev),
        prod: target_view(&r.prod),
        owner_confirmed_at: r.owner_confirmed_at,
        created_by_upn: r.created_by_upn.clone(),
        created_at: r.created_at,
    }
}

fn setup_required(flag: &str) -> ApiError {
    ApiError::new(
        ErrorCode::SetupRequired,
        format!("app deployments are not configured ({flag})"),
    )
    .with_hint("An administrator must configure the app domains.")
}

fn release_not_found(app: &AppRecord, number: u32) -> ApiError {
    ApiError::not_found(format!("`{}` has no release {number}", app.slug))
}

fn request_id_reused(what: &str) -> ApiError {
    ApiError::invalid_input(format!("request_id was already used for {what}"))
        .with_details(json!({ "reason": REASON_REQUEST_ID_REUSED }))
}

// ---------------------------------------------------------------------------------------
// Deploy dev
// ---------------------------------------------------------------------------------------

/// Inputs of `deploy dev`, persisted before any change so a retry makes the same release.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CreateInput {
    release_id: String,
    source_commit: String,
    template_version: String,
    host_nonce: String,
    expires_at: chrono::DateTime<Utc>,
}

async fn create_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Json(req): Json<ReleaseCreateRequest>,
) -> ApiResult<ReleaseView> {
    ok_json(create_release(&state, &caller, &key, req).await?)
}

/// `POST /api/v1/apps/{app}/releases`: freezes a saved commit as the next release, builds
/// it once and serves it for review. Idempotent on `request_id`.
pub async fn create_release(
    state: &ApiState,
    caller: &CallerIdentity,
    key: &str,
    req: ReleaseCreateRequest,
) -> Result<ReleaseView, ApiError> {
    validate_request_id(&req.request_id)?;
    let app = load_owned_app(state, caller, key).await?;
    let app = recover_app_operations(state, app).await?;
    let dev_domain = state
        .app_settings
        .apps_dev_domain
        .clone()
        .ok_or_else(|| setup_required("--apps-dev-domain"))?;
    let op = match state
        .apps
        .get_operation(
            &caller.principal_id,
            op_kinds::RELEASE_CREATE,
            &req.request_id,
        )
        .await
        .map_err(app_store_err)?
    {
        Some(op) => op,
        None => {
            ensure_active(&app)?;
            ensure_owner_env_access(state, caller, &app).await?;
            let commit = match req
                .commit
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                None => app.draft.commit.clone(),
                Some(c) if c == app.draft.commit => c.to_string(),
                Some(c) => {
                    if !in_draft_history(state, &app, c).await? {
                        return Err(ApiError::invalid_input(format!(
                            "commit `{c}` is not in the saved history of `{}`",
                            app.slug
                        )));
                    }
                    c.to_string()
                }
            };
            let input = CreateInput {
                release_id: random_hex(RELEASE_ID_BYTES),
                source_commit: commit,
                template_version: app.template_version.clone(),
                host_nonce: random_lower_alnum(HOST_NONCE_LEN),
                expires_at: Utc::now() + Duration::hours(limits::REVIEW_TTL_HOURS),
            };
            state
                .apps
                .begin_operation(NewOperation {
                    actor_id: caller.principal_id.clone(),
                    kind: op_kinds::RELEASE_CREATE.into(),
                    request_id: req.request_id.clone(),
                    app_id: Some(app.id.clone()),
                    unique_key: None,
                    input: serde_json::to_value(&input)
                        .map_err(|e| ApiError::internal(e.to_string()))?,
                })
                .await
                .map_err(app_store_err)?
                .0
        }
    };
    if op.app_id.as_deref() != Some(app.id.as_str()) {
        return Err(request_id_reused("a release of another app"));
    }
    let input: CreateInput = decode_json(&op.input, "release input")?;
    if op.state == OperationState::Failed {
        return Err(error_from_json(op.result.as_ref()));
    }
    if op.state == OperationState::Done {
        let record = state
            .apps
            .get_release_by_id(&input.release_id)
            .await
            .map_err(app_store_err)?
            .ok_or_else(|| ApiError::internal("the release of a finished deploy is missing"))?;
        return Ok(release_view(&record));
    }
    let (record, created) = match state
        .apps
        .create_release(
            NewRelease {
                app_id: app.id.clone(),
                release_id: input.release_id.clone(),
                source_commit: input.source_commit.clone(),
                template_version: input.template_version.clone(),
                host_nonce: input.host_nonce.clone(),
                dev_domain,
                expires_at: input.expires_at,
                created_by: caller.principal_id.clone(),
                created_by_upn: caller.upn.clone(),
                now: Utc::now(),
            },
            &op.id,
        )
        .await
    {
        Ok(created) => created,
        // Left pending: after the app is resumed, the same request_id deploys.
        Err(StoreError::Conflict(msg)) => {
            let current = state.apps.get_app(&app.id).await.map_err(app_store_err)?;
            if let Some(current) = current {
                ensure_active(&current)?;
            }
            return Err(ApiError::conflict(msg));
        }
        Err(err) => return Err(app_store_err(err)),
    };
    let record = start_build(state, app.repo_id, record).await;
    state
        .apps
        .finish_operation(
            &op.id,
            OperationState::Done,
            json!({ "release_id": record.release_id, "number": record.number }),
        )
        .await
        .map_err(app_store_err)?;
    if created {
        state
            .record_audit(
                &caller.principal_id,
                &caller.upn,
                None,
                "app.release.create",
                true,
                json!({
                    "app_id": app.id,
                    "number": record.number,
                    "release_id": record.release_id,
                    "source_commit": record.source_commit,
                    "reused_image": record.build == BuildStatus::Built,
                }),
            )
            .await;
    }
    Ok(release_view(&record))
}

// ---------------------------------------------------------------------------------------
// Build tracking
// ---------------------------------------------------------------------------------------

/// Starts the pipeline for a `pending` release. A failure leaves it pending; the
/// maintenance pass retries.
async fn start_build(state: &ApiState, repo_id: u64, record: ReleaseRecord) -> ReleaseRecord {
    if record.build != BuildStatus::Pending {
        return record;
    }
    let dispatch = BuildDispatch {
        release_id: record.release_id.clone(),
        app_id: record.app_id.clone(),
        repo_id,
        source_commit: record.source_commit.clone(),
        template_version: record.template_version.clone(),
    };
    let update = match state.source.dispatch_build(&dispatch).await {
        Ok(()) => BuildUpdate {
            status: Some(BuildStatus::Dispatched),
            message: Some(None),
            ..BuildUpdate::default()
        },
        Err(err) => {
            tracing::warn!(release_id = %record.release_id, error = %err, "could not start a build");
            BuildUpdate {
                message: Some(Some(
                    "the build could not be started yet; it is retried automatically".into(),
                )),
                ..BuildUpdate::default()
            }
        }
    };
    match state.apps.update_build(&record.release_id, update).await {
        Ok(updated) => updated,
        Err(err) => {
            tracing::warn!(release_id = %record.release_id, error = %err, "could not record a build start");
            record
        }
    }
}

/// What `deploy status` shows for a failed build: the pipeline's own reason when it gave
/// one, and the run's link.
/// Longest piece of pipeline or deployer text kept in a release's build message.
pub const MAX_BUILD_DETAIL_CHARS: usize = 500;

/// Pipeline and deployer text can carry the app's own output. It is kept as one bounded
/// line without control characters, so it cannot rewrite a terminal or bloat a record;
/// pages escape it like any other value.
pub fn bounded_detail(raw: &str) -> String {
    let flat: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let words: Vec<&str> = flat.split_whitespace().collect();
    let line = words.join(" ");
    if line.chars().count() <= MAX_BUILD_DETAIL_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_BUILD_DETAIL_CHARS - 1).collect();
    cut.push('\u{2026}');
    cut
}

fn build_failure_message(run: &agent_devbox_source::BuildRun) -> String {
    match run.message.as_deref().map(bounded_detail) {
        Some(reason) if !reason.is_empty() => format!(
            "build run {} attempt {} failed: {} ({})",
            run.run_id, run.run_attempt, reason, run.url
        ),
        _ => format!(
            "build run {} attempt {} failed: {}",
            run.run_id, run.run_attempt, run.url
        ),
    }
}

/// Brings an open build up to date with its pipeline run. Never marks it `built`: only
/// the dev deployer's import report does that.
pub async fn track_build(state: &ApiState, repo_id: u64, record: ReleaseRecord) -> ReleaseRecord {
    match record.build {
        BuildStatus::Pending => return start_build(state, repo_id, record).await,
        BuildStatus::Dispatched | BuildStatus::Running => {}
        BuildStatus::Built | BuildStatus::Failed => return record,
    }
    let run = match state.source.find_build(&record.release_id).await {
        Ok(Some(run)) => run,
        Ok(None) => return record,
        Err(err) => {
            tracing::warn!(release_id = %record.release_id, error = %err, "could not read a build run");
            return record;
        }
    };
    let (status, message) = match run.state {
        BuildRunState::Queued => (BuildStatus::Dispatched, None),
        BuildRunState::Running | BuildRunState::Succeeded => (BuildStatus::Running, None),
        BuildRunState::Failed => (BuildStatus::Failed, Some(Some(build_failure_message(&run)))),
    };
    let unchanged = record.build == status
        && record.build_run_id == Some(run.run_id)
        && record.build_run_attempt == Some(run.run_attempt)
        && record.build_run_state == Some(run.state)
        && record.build_artifact_name.as_deref() == Some(run.artifact_name.as_str())
        && record.build_pipeline_commit.as_deref() == Some(run.pipeline_commit.as_str());
    if unchanged {
        return record;
    }
    let update = BuildUpdate {
        status: Some(status),
        run_id: Some(run.run_id),
        run_attempt: Some(run.run_attempt),
        artifact_name: Some(run.artifact_name.clone()),
        url: Some(run.url.clone()),
        run_state: Some(run.state),
        pipeline_commit: Some(run.pipeline_commit.clone()),
        message,
    };
    match state.apps.update_build(&record.release_id, update).await {
        Ok(updated) => updated,
        Err(err) => {
            tracing::warn!(release_id = %record.release_id, error = %err, "could not record a build run");
            record
        }
    }
}

async fn tracked_releases(
    state: &ApiState,
    app: &AppRecord,
) -> Result<Vec<ReleaseRecord>, ApiError> {
    let releases = state
        .apps
        .list_releases(&app.id)
        .await
        .map_err(app_store_err)?;
    let mut out = Vec::with_capacity(releases.len());
    for r in releases {
        out.push(track_build(state, app.repo_id, r).await);
    }
    Ok(out)
}

async fn list_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
) -> ApiResult<ReleaseListResponse> {
    let app = load_owned_app(&state, &caller, &key).await?;
    let releases = tracked_releases(&state, &app).await?;
    ok_json(ReleaseListResponse {
        releases: releases.iter().map(release_view).collect(),
    })
}

async fn load_release(
    state: &ApiState,
    app: &AppRecord,
    number: u32,
) -> Result<ReleaseRecord, ApiError> {
    let record = state
        .apps
        .get_release(&app.id, number)
        .await
        .map_err(app_store_err)?
        .ok_or_else(|| release_not_found(app, number))?;
    Ok(track_build(state, app.repo_id, record).await)
}

async fn get_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path((key, number)): Path<(String, u32)>,
) -> ApiResult<ReleaseView> {
    let app = load_owned_app(&state, &caller, &key).await?;
    ok_json(release_view(&load_release(&state, &app, number).await?))
}

// ---------------------------------------------------------------------------------------
// The dev deployer's import report
// ---------------------------------------------------------------------------------------

fn valid_digest(digest: &str) -> bool {
    digest
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The import is accepted only for a build the API listed for import (its run succeeded,
/// with this run ID and attempt), that has not failed, and whose evidence names this
/// release, commit and pipeline commit and reports every check passed. The evidence
/// carries no template version, so that cannot be compared here.
fn evidence_mismatches(
    evidence: &BuildEvidence,
    record: &ReleaseRecord,
    app: &AppRecord,
) -> Vec<&'static str> {
    let mut wrong = Vec::new();
    if record.build == BuildStatus::Failed {
        wrong.push("build_failed");
    }
    if record.build_run_state != Some(BuildRunState::Succeeded) {
        wrong.push("not_listed_for_import");
    }
    if record.build_pipeline_commit.as_deref() != Some(evidence.pipeline_commit.as_str()) {
        wrong.push("pipeline_commit");
    }
    if evidence.checks.is_empty() {
        wrong.push("checks_missing");
    } else if evidence.checks.iter().any(|c| !c.passed) {
        wrong.push("checks_failed");
    }
    if evidence.app_id != record.app_id {
        wrong.push("app_id");
    }
    if evidence.release_id != record.release_id {
        wrong.push("release_id");
    }
    if evidence.repo_id != app.repo_id {
        wrong.push("repo_id");
    }
    if evidence.source_commit != record.source_commit {
        wrong.push("source_commit");
    }
    if record.build_run_id != Some(evidence.run_id) {
        wrong.push("run_id");
    }
    if record.build_run_attempt != Some(evidence.run_attempt) {
        wrong.push("run_attempt");
    }
    wrong
}

/// `POST /deployer/v1/dev/built`.
pub async fn record_built(
    state: &ApiState,
    outcome: BuiltOutcome,
) -> Result<ReleaseView, ApiError> {
    let (app_id, release_id) = match &outcome {
        BuiltOutcome::Imported(r) => (r.app_id.clone(), r.release_id.clone()),
        BuiltOutcome::Failed(r) => (r.app_id.clone(), r.release_id.clone()),
    };
    let record = state
        .apps
        .get_release_by_id(&release_id)
        .await
        .map_err(app_store_err)?
        .filter(|r| r.app_id == app_id)
        .ok_or_else(|| ApiError::not_found(format!("release `{release_id}` not found")))?;
    let app = state
        .apps
        .get_app(&record.app_id)
        .await
        .map_err(app_store_err)?
        .ok_or_else(|| ApiError::not_found("app not found"))?;
    let record = track_build(state, app.repo_id, record).await;
    match outcome {
        BuiltOutcome::Imported(report) => {
            let mut wrong = evidence_mismatches(&report.evidence, &record, &app);
            if !valid_digest(&report.image_digest) {
                wrong.push("image_digest");
            }
            if !wrong.is_empty() {
                state
                    .record_audit(
                        "system:deployer-dev",
                        "deployer",
                        None,
                        "app.release.built",
                        false,
                        json!({
                            "app_id": app.id,
                            "number": record.number,
                            "release_id": record.release_id,
                            "mismatched": wrong,
                            "reported_run_id": report.evidence.run_id,
                            "reported_commit": report.evidence.source_commit,
                        }),
                    )
                    .await;
                return Err(ApiError::invalid_input(format!(
                    "build evidence does not match release {}: {}",
                    record.number,
                    wrong.join(", ")
                ))
                .with_details(json!({ "mismatched": wrong })));
            }
            let evidence = serde_json::to_value(&report.evidence)
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let updated = state
                .apps
                .record_built(&record.release_id, &report.image_digest, evidence)
                .await
                .map_err(app_store_err)?;
            state
                .record_audit(
                    "system:deployer-dev",
                    "deployer",
                    None,
                    "app.release.built",
                    true,
                    json!({
                        "app_id": app.id,
                        "number": updated.number,
                        "image_digest": report.image_digest,
                        "run_id": report.evidence.run_id,
                    }),
                )
                .await;
            Ok(release_view(&updated))
        }
        BuiltOutcome::Failed(report) => {
            if record.build == BuildStatus::Built {
                return Err(ApiError::conflict(format!(
                    "release {} is already built",
                    record.number
                )));
            }
            let message = bounded_detail(&report.message);
            let updated = state
                .apps
                .update_build(
                    &record.release_id,
                    BuildUpdate {
                        status: Some(BuildStatus::Failed),
                        message: Some(Some(format!("import failed: {message}"))),
                        ..BuildUpdate::default()
                    },
                )
                .await
                .map_err(app_store_err)?;
            state
                .record_audit(
                    "system:deployer-dev",
                    "deployer",
                    None,
                    "app.release.import_failed",
                    true,
                    json!({ "app_id": app.id, "number": updated.number, "message": message }),
                )
                .await;
            Ok(release_view(&updated))
        }
    }
}

// ---------------------------------------------------------------------------------------
// Promote and roll back
// ---------------------------------------------------------------------------------------

/// What a promote or rollback request persists: the release and the confirmation ID, so a
/// retry issues the same confirmation once.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SwitchInput {
    release: u32,
    confirmation_id: String,
}

/// A finished operation answers a retry with the confirmation it issued.
async fn replay_switch(
    state: &ApiState,
    op: &OperationRecord,
) -> Result<Option<ConfirmationRequired>, ApiError> {
    match op.state {
        OperationState::Done => Ok(Some(confirm::replay(state, op).await?)),
        OperationState::Failed => Err(error_from_json(op.result.as_ref())),
        OperationState::Pending => Ok(None),
    }
}

async fn begin_switch(
    state: &ApiState,
    caller: &CallerIdentity,
    app: &AppRecord,
    kind: &str,
    request_id: &str,
    release: u32,
) -> Result<(OperationRecord, SwitchInput), ApiError> {
    let input = SwitchInput {
        release,
        confirmation_id: confirm::new_confirmation_id(),
    };
    let (op, _) = state
        .apps
        .begin_operation(NewOperation {
            actor_id: caller.principal_id.clone(),
            kind: kind.into(),
            request_id: request_id.into(),
            app_id: Some(app.id.clone()),
            unique_key: None,
            input: serde_json::to_value(&input).map_err(|e| ApiError::internal(e.to_string()))?,
        })
        .await
        .map_err(app_store_err)?;
    let input: SwitchInput = decode_json(&op.input, "release switch input")?;
    if op.app_id.as_deref() != Some(app.id.as_str()) || input.release != release {
        return Err(request_id_reused("another release"));
    }
    Ok((op, input))
}

async fn promote_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path((key, number)): Path<(String, u32)>,
    Json(req): Json<ReleasePromoteRequest>,
) -> ApiResult<ConfirmationRequired> {
    ok_json(promote(&state, &caller, &key, number, req).await?)
}

/// `POST /api/v1/apps/{app}/releases/{number}/promote`: asks the owner to confirm, in the
/// browser, publishing exactly this release's image to production.
pub async fn promote(
    state: &ApiState,
    caller: &CallerIdentity,
    key: &str,
    number: u32,
    req: ReleasePromoteRequest,
) -> Result<ConfirmationRequired, ApiError> {
    validate_request_id(&req.request_id)?;
    let app = load_owned_app(state, caller, key).await?;
    if let Some(op) = state
        .apps
        .get_operation(
            &caller.principal_id,
            op_kinds::RELEASE_PROMOTE,
            &req.request_id,
        )
        .await
        .map_err(app_store_err)?
    {
        if let Some(done) = replay_switch(state, &op).await? {
            return Ok(done);
        }
    }
    ensure_active(&app)?;
    ensure_no_restore_pending(state).await?;
    ensure_owner_env_access(state, caller, &app).await?;
    let prod_host = state
        .app_settings
        .prod_host(&app.slug)
        .ok_or_else(|| setup_required("--apps-prod-domain"))?;
    let release = load_release(state, &app, number).await?;
    let digest = match (release.build, release.image_digest.clone()) {
        (BuildStatus::Built, Some(digest)) => digest,
        (BuildStatus::Failed, _) => {
            return Err(refused(
                ErrorCode::Conflict,
                reasons::BUILD_FAILED,
                format!(
                    "release {number} failed to build: {}",
                    release
                        .build_message
                        .as_deref()
                        .unwrap_or("see the build run")
                ),
            )
            .with_hint("Fix the problem, save, and deploy a new release for review."));
        }
        _ => {
            return Err(refused(
                ErrorCode::Conflict,
                reasons::BUILD_NOT_READY,
                format!("release {number} is still building"),
            )
            .with_hint("Wait for the review deployment to come up, then try again."));
        }
    };
    if release.dev_served_at.is_none() {
        return Err(refused(
            ErrorCode::Conflict,
            reasons::NOT_REVIEWED,
            format!("release {number} has not served for review yet"),
        )
        .with_hint("Publish the version reviewers saw: wait until its review link works."));
    }
    if release.prod.requested == RequestedState::Serve {
        return Err(ApiError::conflict(format!(
            "release {number} is already the production release"
        )));
    }
    let live = state
        .apps
        .list_releases(&app.id)
        .await
        .map_err(app_store_err)?
        .into_iter()
        .find(|r| r.prod.requested == RequestedState::Serve);
    let (op, input) = begin_switch(
        state,
        caller,
        &app,
        op_kinds::RELEASE_PROMOTE,
        &req.request_id,
        number,
    )
    .await?;
    let summary = format!(
        "Publish release {number} of \u{201c}{}\u{201d} (commit {}, image {}) to production at https://{prod_host}{}.",
        app.name,
        short_commit(&release.source_commit),
        short_digest(&digest),
        match &live {
            Some(live) => format!(", replacing release {}", live.number),
            None => String::new(),
        }
    );
    let record = confirm::build(NewConfirmation {
        id: input.confirmation_id,
        app: &app,
        kind: ConfirmationKind::Release,
        required_role: agent_devbox_protocol::AppRole::Owner,
        requested_by: caller,
        summary,
        payload: json!({
            "target": "prod",
            "release": number,
            "release_id": release.release_id,
            "source_commit": release.source_commit,
            "image_digest": digest,
            "prod_host": prod_host,
            "previous": live.as_ref().map(|r| r.number),
        }),
        prod_revision: Some(app.prod_revision),
        image_digest: Some(digest.clone()),
        release_number: Some(number),
        operation_id: Some(op.id.clone()),
        parent_id: None,
    });
    let required = confirm::issue(state, &op, vec![record]).await?;
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            None,
            "app.release.promote_requested",
            true,
            json!({ "app_id": app.id, "number": number, "image_digest": digest }),
        )
        .await;
    Ok(required)
}

async fn rollback_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Json(req): Json<RollbackRequest>,
) -> ApiResult<ConfirmationRequired> {
    ok_json(rollback(&state, &caller, &key, req).await?)
}

/// `POST /api/v1/apps/{app}/rollback`: asks the owner to confirm returning production to
/// an earlier release. Grants are never touched.
pub async fn rollback(
    state: &ApiState,
    caller: &CallerIdentity,
    key: &str,
    req: RollbackRequest,
) -> Result<ConfirmationRequired, ApiError> {
    validate_request_id(&req.request_id)?;
    let app = load_owned_app(state, caller, key).await?;
    if let Some(op) = state
        .apps
        .get_operation(
            &caller.principal_id,
            op_kinds::RELEASE_ROLLBACK,
            &req.request_id,
        )
        .await
        .map_err(app_store_err)?
    {
        if let Some(done) = replay_switch(state, &op).await? {
            return Ok(done);
        }
    }
    ensure_active(&app)?;
    ensure_no_restore_pending(state).await?;
    ensure_owner_env_access(state, caller, &app).await?;
    let prod_host = state
        .app_settings
        .prod_host(&app.slug)
        .ok_or_else(|| setup_required("--apps-prod-domain"))?;
    let releases = state
        .apps
        .list_releases(&app.id)
        .await
        .map_err(app_store_err)?;
    let live = releases
        .iter()
        .find(|r| r.prod.requested == RequestedState::Serve)
        .cloned()
        .ok_or_else(|| ApiError::conflict(format!("`{}` has no production release", app.slug)))?;
    // `releases` are this app's only, so `to` cannot name another app's release.
    let target = match req.to {
        Some(n) => releases
            .iter()
            .find(|r| r.number == n)
            .cloned()
            .ok_or_else(|| release_not_found(&app, n))?,
        None => releases
            .iter()
            .filter(|r| r.number != live.number && r.prod_last_healthy_at.is_some())
            .max_by_key(|r| (r.prod_last_healthy_at, r.number))
            .cloned()
            .ok_or_else(|| {
                ApiError::conflict("no earlier release has served production healthily")
                    .with_hint("Name the release to return to with `--to`.")
            })?,
    };
    confirm::rollback_target_ok(&target)?;
    let digest = match (&target.build, &target.image_digest) {
        (BuildStatus::Built, Some(digest)) => digest.clone(),
        _ => {
            return Err(refused(
                ErrorCode::Conflict,
                reasons::BUILD_NOT_READY,
                format!("release {} has no built image to return to", target.number),
            ))
        }
    };
    let (op, input) = begin_switch(
        state,
        caller,
        &app,
        op_kinds::RELEASE_ROLLBACK,
        &req.request_id,
        target.number,
    )
    .await?;
    let summary = format!(
        "Return production of \u{201c}{}\u{201d} at https://{prod_host} from release {} to release {} (commit {}, image {}). Viewers are not changed.",
        app.name,
        live.number,
        target.number,
        short_commit(&target.source_commit),
        short_digest(&digest),
    );
    let record = confirm::build(NewConfirmation {
        id: input.confirmation_id,
        app: &app,
        kind: ConfirmationKind::Rollback,
        required_role: agent_devbox_protocol::AppRole::Owner,
        requested_by: caller,
        summary,
        payload: json!({
            "target": "prod",
            "release": target.number,
            "release_id": target.release_id,
            "source_commit": target.source_commit,
            "image_digest": digest,
            "prod_host": prod_host,
            "from": live.number,
            "from_commit": live.source_commit,
        }),
        prod_revision: Some(app.prod_revision),
        image_digest: Some(digest.clone()),
        release_number: Some(target.number),
        operation_id: Some(op.id.clone()),
        parent_id: None,
    });
    let required = confirm::issue(state, &op, vec![record]).await?;
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            None,
            "app.release.rollback_requested",
            true,
            json!({ "app_id": app.id, "from": live.number, "to": target.number }),
        )
        .await;
    Ok(required)
}

// ---------------------------------------------------------------------------------------
// Publishing: `main` and the repository stamps follow production
// ---------------------------------------------------------------------------------------

/// Once prod serves `release` at its requested revision: fast-forwards `main` to its
/// commit (never backwards) and stamps the repository. Source-host failures are retried on
/// later reports and never block recording what was observed.
pub async fn publish_live(state: &ApiState, app: &AppRecord, release: &ReleaseRecord) {
    if release.prod.requested != RequestedState::Serve
        || release.prod_published_revision == Some(release.prod.revision)
    {
        return;
    }
    let current = match state.source.read_ref(app.repo_id, RELEASED_BRANCH).await {
        Ok(current) => current,
        Err(err) => {
            tracing::warn!(app_id = %app.id, error = %err, "could not read `main`; retried later");
            return;
        }
    };
    // A rollback returns to older work: `main` keeps the newest released commit.
    if !release.prod_rollback && current.as_deref() != Some(release.source_commit.as_str()) {
        match state
            .source
            .advance_ref(
                app.repo_id,
                RELEASED_BRANCH,
                current.as_deref(),
                &release.source_commit,
            )
            .await
        {
            Ok(RefAdvance::Advanced) | Ok(RefAdvance::AlreadyAt) => {}
            Ok(RefAdvance::Conflict { actual }) => {
                tracing::warn!(app_id = %app.id, ?actual, "`main` moved while publishing; retried later");
                return;
            }
            // A rollback or an older release: `main` keeps the newest released commit.
            Err(SourceError::Denied(msg)) => {
                tracing::info!(app_id = %app.id, number = release.number, %msg, "left `main` where it is");
            }
            Err(err) => {
                tracing::warn!(app_id = %app.id, error = %err, "could not move `main`; retried later");
                return;
            }
        }
    }
    let mut properties = BTreeMap::new();
    properties.insert(
        stamps::REPO_LIVE_RELEASE.to_string(),
        release.number.to_string(),
    );
    properties.insert(
        stamps::REPO_LIVE_COMMIT.to_string(),
        release.source_commit.clone(),
    );
    if let Some(digest) = &release.image_digest {
        properties.insert(stamps::REPO_LIVE_DIGEST.to_string(), digest.clone());
    }
    if let Err(err) = state.source.stamp_repo(app.repo_id, &properties).await {
        tracing::warn!(app_id = %app.id, error = %err, "could not stamp the repository; retried later");
        return;
    }
    if let Err(err) = state
        .apps
        .mark_published(&app.id, release.number, release.prod.revision)
        .await
    {
        tracing::warn!(app_id = %app.id, error = %err, "could not record publishing");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_must_be_sha256() {
        assert!(valid_digest(&format!("sha256:{}", "a".repeat(64))));
        assert!(!valid_digest(&format!("sha256:{}", "a".repeat(63))));
        assert!(!valid_digest("latest"));
    }

    #[test]
    fn a_failed_build_says_why() {
        let mut run = agent_devbox_source::BuildRun {
            release_id: "rel".into(),
            run_id: 7,
            run_attempt: 2,
            state: BuildRunState::Failed,
            artifact_name: "image-rel".into(),
            pipeline_commit: "0".repeat(40),
            url: "https://source.example.com/runs/7".into(),
            message: Some("  npm test: 3 failing  ".into()),
        };
        assert_eq!(
            build_failure_message(&run),
            "build run 7 attempt 2 failed: npm test: 3 failing (https://source.example.com/runs/7)"
        );
        run.message = Some(" ".into());
        assert_eq!(
            build_failure_message(&run),
            "build run 7 attempt 2 failed: https://source.example.com/runs/7"
        );
        run.message = Some("x".repeat(2000));
        let long = build_failure_message(&run);
        assert!(
            long.contains(&format!("{}\u{2026}", "x".repeat(499))),
            "{long}"
        );
        assert!(!long.contains(&"x".repeat(500)));
        // App output: escape sequences and line breaks never reach a terminal or a page.
        run.message = Some("FAIL\u{1b}[2J\r\n<script>x</script>\u{7}".into());
        let msg = build_failure_message(&run);
        assert!(!msg.chars().any(char::is_control), "{msg:?}");
        assert!(msg.contains("FAIL [2J <script>x</script> ("), "{msg}");
        assert!(!crate::apps::web::html_escape(&msg).contains("<script>"));
    }
}
