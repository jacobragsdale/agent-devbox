//! Previews: the owner's working copy, running at a private address while they edit.
//!
//! A push asks for one saved commit. The dev deployer polls for what to run, fetches that
//! commit's files here, runs it and reports. The API starts nothing itself and holds no
//! cluster credential. A preview is never what gets published: a release is built from the
//! saved commit on its own.

use std::time::{Duration, Instant};

use agent_devbox_protocol::{
    app_routes, limits, reasons, AppState, DesiredPreview, DesiredPreviews, ErrorCode,
    PreviewReport, PreviewRequest, PreviewScreenshot, PreviewState, PreviewView, SourceSnapshot,
    Target,
};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::api_routes::ApiState;
use crate::apps::deployer_api::authorize;
use crate::apps::routes::{load_owned_app, snapshot};
use crate::apps::save::read_commit_files;
use crate::apps::store::{AppRecord, AppStore};
use crate::apps::{app_store_err, ensure_active, ensure_owner_env_access};
use crate::auth::CallerIdentity;
use crate::error::{ok_json, ApiError, ApiResult};
use crate::store::StoreError;

/// How often a waiting request looks again. Any API replica sees a change this soon.
const POLL: Duration = Duration::from_millis(200);
/// Room for a base64 screenshot and the checks.
const REPORT_BODY_LIMIT: usize = 8 * 1024 * 1024;
const MAX_CHECKS: usize = 20;
const MAX_DETAIL_CHARS: usize = 2000;

pub fn user_routes(router: Router<ApiState>) -> Router<ApiState> {
    router
        .route(app_routes::APP_PREVIEW, get(get_handler).post(post_handler))
        .route(app_routes::APP_PREVIEW_SCREENSHOT, get(screenshot_handler))
}

/// Outside the user authentication layer: each checks the dev deployer's token.
pub fn deployer_routes(router: Router<ApiState>) -> Router<ApiState> {
    router
        .route(app_routes::DEPLOYER_PREVIEWS, get(desired_handler))
        .route(
            app_routes::DEPLOYER_PREVIEW,
            axum::routing::post(report_handler).layer(DefaultBodyLimit::max(REPORT_BODY_LIMIT)),
        )
        .route(app_routes::DEPLOYER_PREVIEW_SOURCE, get(source_handler))
}

// ---------------------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct PreviewRecord {
    pub app_id: String,
    pub commit: String,
    pub requested_at: DateTime<Utc>,
    /// The last report on `commit`, without its screenshot.
    pub report: Option<PreviewReport>,
    pub has_screenshot: bool,
}

fn idle_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - chrono::Duration::hours(limits::PREVIEW_IDLE_HOURS)
}

impl PreviewRecord {
    pub fn is_idle(&self, now: DateTime<Utc>) -> bool {
        self.requested_at <= idle_cutoff(now)
    }
}

type PreviewRow = (String, String, DateTime<Utc>, Option<Value>, bool);

fn record(
    (app_id, commit, requested_at, report, has_screenshot): PreviewRow,
) -> Result<PreviewRecord, StoreError> {
    Ok(PreviewRecord {
        app_id,
        commit,
        requested_at,
        report: report
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| StoreError::InvalidState(format!("preview report: {e}")))?,
        has_screenshot,
    })
}

impl AppStore {
    /// Asks for `commit`, the newest saved version. `false` when a newer one was saved.
    /// What was reported stays when the same commit is still running, and is forgotten when
    /// the runner has to start on it or the platform had failed.
    pub async fn request_preview(
        &self,
        app_id: &str,
        commit: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let kept = "p.source_commit = $2 AND p.requested_at > $4 \
                    AND NOT COALESCE((p.report->>'platform_failure')::boolean, FALSE)";
        let asked = sqlx::query(&format!(
            "INSERT INTO previews AS p (app_id, source_commit, requested_at) \
             SELECT id, $2, $3 FROM apps WHERE id = $1 AND draft_commit = $2 \
             ON CONFLICT (app_id) DO UPDATE SET source_commit = EXCLUDED.source_commit, \
                requested_at = EXCLUDED.requested_at, \
                report = CASE WHEN {kept} THEN p.report END, \
                screenshot = CASE WHEN {kept} THEN p.screenshot END, \
                reported_at = CASE WHEN {kept} THEN p.reported_at END"
        ))
        .bind(app_id)
        .bind(commit)
        .bind(now)
        .bind(idle_cutoff(now))
        .execute(&self.pool)
        .await?;
        if asked.rows_affected() == 0 {
            return Ok(false);
        }
        // One person, or everyone together, must not take what others need to work.
        sqlx::query(
            "UPDATE previews SET requested_at = $2 WHERE app_id IN ( \
                SELECT app_id FROM ( \
                    SELECT p.app_id, a.owner_id, \
                        ROW_NUMBER() OVER (PARTITION BY a.owner_id ORDER BY p.requested_at DESC) AS own, \
                        ROW_NUMBER() OVER (ORDER BY p.requested_at DESC) AS any_one \
                    FROM previews p JOIN apps a ON a.id = p.app_id WHERE p.requested_at > $2 \
                ) AS running WHERE (own > $3 OR any_one > $4) AND app_id <> $1)",
        )
        .bind(app_id)
        .bind(idle_cutoff(now))
        .bind(limits::PREVIEWS_PER_OWNER)
        .bind(limits::PREVIEWS_IN_ALL)
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    pub async fn get_preview(&self, app_id: &str) -> Result<Option<PreviewRecord>, StoreError> {
        let row: Option<PreviewRow> = sqlx::query_as(
            "SELECT app_id, source_commit, requested_at, report, screenshot IS NOT NULL \
             FROM previews WHERE app_id = $1",
        )
        .bind(app_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(record).transpose()
    }

    /// Previews in use since `cutoff`, of active apps.
    pub async fn list_active_previews(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<PreviewRecord>, StoreError> {
        let rows: Vec<PreviewRow> = sqlx::query_as(
            "SELECT p.app_id, p.source_commit, p.requested_at, p.report, p.screenshot IS NOT NULL \
             FROM previews p JOIN apps a ON a.id = p.app_id \
             WHERE p.requested_at > $1 AND a.state = 'active' ORDER BY p.app_id",
        )
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(record).collect()
    }

    pub async fn preview_screenshot(
        &self,
        app_id: &str,
        commit: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let row: Option<(Option<Vec<u8>>,)> = sqlx::query_as(
            "SELECT screenshot FROM previews WHERE app_id = $1 AND source_commit = $2",
        )
        .bind(app_id)
        .bind(commit)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(|(png,)| png))
    }

    /// Records a report on the commit that is asked for now. `false` for any other commit.
    pub async fn record_preview(
        &self,
        app_id: &str,
        report: &PreviewReport,
        screenshot: Option<&[u8]>,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let value =
            serde_json::to_value(report).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let done = sqlx::query(
            "UPDATE previews SET report = $3, screenshot = COALESCE($4, screenshot), \
                reported_at = $5 WHERE app_id = $1 AND source_commit = $2",
        )
        .bind(app_id)
        .bind(&report.commit)
        .bind(&value)
        .bind(screenshot)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }
}

// ---------------------------------------------------------------------------------------
// The owner's side
// ---------------------------------------------------------------------------------------

fn preview_host(state: &ApiState, app: &AppRecord) -> Result<String, ApiError> {
    state.app_settings.preview_host(&app.slug).ok_or_else(|| {
        ApiError::new(
            ErrorCode::SetupRequired,
            "previews are not set up on this server (--apps-dev-domain)",
        )
    })
}

fn view(state: &ApiState, app: &AppRecord, p: &PreviewRecord) -> Result<PreviewView, ApiError> {
    let idle = p.is_idle(Utc::now());
    let (preview_state, message, checks, finished) = match &p.report {
        _ if idle => (PreviewState::Stopped, None, Vec::new(), true),
        Some(r) => (r.state, r.message.clone(), r.checks.clone(), r.finished),
        None => (PreviewState::Waiting, None, Vec::new(), false),
    };
    Ok(PreviewView {
        commit: p.commit.clone(),
        state: preview_state,
        url: format!("https://{}/", preview_host(state, app)?),
        message,
        checks,
        finished,
        platform_failure: !idle && p.report.as_ref().is_some_and(|r| r.platform_failure),
        has_screenshot: p.has_screenshot,
        requested_at: p.requested_at,
    })
}

/// The preview as the owner's status shows it, when there ever was one.
pub async fn current_view(
    state: &ApiState,
    app: &AppRecord,
) -> Result<Option<PreviewView>, ApiError> {
    if state.app_settings.preview_host(&app.slug).is_none() {
        return Ok(None);
    }
    let record = state
        .apps
        .get_preview(&app.id)
        .await
        .map_err(app_store_err)?;
    record.map(|p| view(state, app, &p)).transpose()
}

async fn load_preview(state: &ApiState, app: &AppRecord) -> Result<PreviewRecord, ApiError> {
    state
        .apps
        .get_preview(&app.id)
        .await
        .map_err(app_store_err)?
        .ok_or_else(|| ApiError::not_found(format!("`{}` has no preview yet", app.slug)))
}

async fn post_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Json(req): Json<PreviewRequest>,
) -> ApiResult<PreviewView> {
    let app = load_owned_app(&state, &caller, &key).await?;
    ensure_owner_env_access(&state, &caller, &app).await?;
    ensure_active(&app)?;
    preview_host(&state, &app)?;
    let wanted = req.commit.as_deref().unwrap_or(&app.draft.commit);
    let asked = state
        .apps
        .request_preview(&app.id, wanted, Utc::now())
        .await
        .map_err(app_store_err)?;
    if !asked {
        return Err(ApiError::new(
            ErrorCode::Conflict,
            format!("`{wanted}` is not the newest saved version of this app, and the preview shows only that"),
        )
        .with_details(json!({ "reason": reasons::SAVE_PARENT_MISMATCH })));
    }
    ok_json(view(&state, &app, &load_preview(&state, &app).await?)?)
}

#[derive(Debug, Default, Deserialize)]
struct WaitQuery {
    /// Answer once this commit is finished, or another one was asked for.
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    wait: u64,
}

pub(super) fn deadline(wait: u64) -> Instant {
    Instant::now() + Duration::from_secs(wait.min(limits::PREVIEW_MAX_WAIT_SECS))
}

async fn get_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Query(query): Query<WaitQuery>,
) -> ApiResult<PreviewView> {
    let app = load_owned_app(&state, &caller, &key).await?;
    let until = deadline(query.wait);
    loop {
        let shown = view(&state, &app, &load_preview(&state, &app).await?)?;
        let other = query.commit.as_ref().is_some_and(|c| *c != shown.commit);
        if shown.finished || other || Instant::now() >= until {
            return ok_json(shown);
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn screenshot_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
) -> ApiResult<PreviewScreenshot> {
    let app = load_owned_app(&state, &caller, &key).await?;
    let p = load_preview(&state, &app).await?;
    let png = state
        .apps
        .preview_screenshot(&app.id, &p.commit)
        .await
        .map_err(app_store_err)?
        .ok_or_else(|| ApiError::not_found("this preview has no screenshot"))?;
    ok_json(PreviewScreenshot {
        commit: p.commit,
        png_b64: base64::engine::general_purpose::STANDARD.encode(png),
    })
}

// ---------------------------------------------------------------------------------------
// The deployer's side
// ---------------------------------------------------------------------------------------

async fn desired_previews(state: &ApiState) -> Result<DesiredPreviews, ApiError> {
    let mut previews = Vec::new();
    for p in state
        .apps
        .list_active_previews(idle_cutoff(Utc::now()))
        .await
        .map_err(app_store_err)?
    {
        let Some(app) = state.apps.get_app(&p.app_id).await.map_err(app_store_err)? else {
            continue;
        };
        previews.push(DesiredPreview {
            host: preview_host(state, &app)?,
            app_id: app.id,
            slug: app.slug,
            needs_report: !p.report.is_some_and(|r| r.finished && !r.platform_failure),
            commit: p.commit,
            template: app.template,
            template_version: app.template_version,
        });
    }
    Ok(DesiredPreviews {
        cursor: cursor_of(&previews)?,
        previews,
    })
}

/// A deployer's long poll: answer once the cursor differs from `since`, or after `wait` seconds.
#[derive(Debug, Default, Deserialize)]
pub(super) struct DesiredQuery {
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub wait: u64,
}

/// Names what a deployer is asked for. Equal lists have equal cursors.
pub(super) fn cursor_of(asked: &impl serde::Serialize) -> Result<String, ApiError> {
    let text = serde_json::to_vec(asked).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(hex::encode(&Sha256::digest(text)[..16]))
}

async fn desired_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<DesiredQuery>,
) -> ApiResult<DesiredPreviews> {
    authorize(&state, &headers, Target::Dev)?;
    let until = deadline(query.wait);
    loop {
        let desired = desired_previews(&state).await?;
        if query.since.as_ref() != Some(&desired.cursor) || Instant::now() >= until {
            return ok_json(desired);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The active app whose preview a deployer names, with what that preview must show.
async fn asked_for(state: &ApiState, app_id: &str) -> Result<(AppRecord, PreviewRecord), ApiError> {
    let missing = || ApiError::not_found(format!("no preview of `{app_id}` is asked for"));
    let app = state
        .apps
        .get_app(app_id)
        .await
        .map_err(app_store_err)?
        .filter(|a| a.id == app_id && a.state == AppState::Active)
        .ok_or_else(missing)?;
    let p = state
        .apps
        .get_preview(app_id)
        .await
        .map_err(app_store_err)?
        .filter(|p| !p.is_idle(Utc::now()))
        .ok_or_else(missing)?;
    Ok((app, p))
}

/// The files of the commit the preview must show now, and of no other commit.
async fn source_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(app_id): Path<String>,
) -> ApiResult<SourceSnapshot> {
    authorize(&state, &headers, Target::Dev)?;
    let (app, p) = asked_for(&state, &app_id).await?;
    let files = read_commit_files(&state, app.repo_id, &p.commit).await?;
    ok_json(snapshot(p.commit, files))
}

fn bounded(text: &str) -> String {
    let clean = agent_devbox_protocol::redact_text(text, &[]);
    if clean.chars().count() <= MAX_DETAIL_CHARS {
        return clean;
    }
    let cut: String = clean.chars().take(MAX_DETAIL_CHARS).collect();
    format!("{cut}\n... (cut)")
}

async fn report_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(app_id): Path<String>,
    Json(mut report): Json<PreviewReport>,
) -> ApiResult<Value> {
    authorize(&state, &headers, Target::Dev)?;
    let (app, _) = asked_for(&state, &app_id).await?;
    let png = report
        .screenshot_b64
        .take()
        .map(|b| base64::engine::general_purpose::STANDARD.decode(b))
        .transpose()
        .map_err(|e| ApiError::invalid_input(format!("the screenshot is not base64: {e}")))?;
    if let Some(png) = &png {
        if png.len() > limits::MAX_SCREENSHOT_BYTES || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(ApiError::invalid_input(
                "the screenshot is not a PNG of a size this server takes",
            ));
        }
    }
    // Everything in a report can quote what the app printed.
    report.message = report.message.as_deref().map(bounded);
    report.checks.truncate(MAX_CHECKS);
    for check in &mut report.checks {
        check.name = check.name.chars().take(80).collect();
        check.detail = bounded(&check.detail);
    }
    let recorded = state
        .apps
        .record_preview(&app.id, &report, png.as_deref(), Utc::now())
        .await
        .map_err(app_store_err)?;
    ok_json(json!({ "recorded": recorded }))
}
