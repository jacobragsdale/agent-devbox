//! The deployer contract. Each deployer holds its own cluster and registry credentials and
//! pulls decisions from here with a bearer token for its one target; the API never holds
//! cluster or registry credentials and never pushes.
//!
//! `desired` is all or nothing: a store error answers 5xx, never a partial list a deployer
//! could read as "remove the rest".

use std::collections::HashMap;
use std::time::{Duration, Instant};

use agent_devbox_protocol::{
    app_routes, AppState, BuildRef, BuildStatus, BuiltOutcome, DesiredDeployment, DesiredResponse,
    DesiredState, ObservedAck, ObservedReport, ObservedState, ReleaseView, RequestedState,
    SourceSnapshot, Target,
};
use agent_devbox_source::BuildRunState;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde_json::json;

use crate::api_routes::ApiState;
use crate::apps::preview::{cursor_of, deadline, DesiredQuery};
use crate::apps::release_store::{ObservedOutcome, ObservedUpdate, ReleaseRecord};
use crate::apps::releases::{publish_live, record_built};
use crate::apps::routes::snapshot;
use crate::apps::save::read_commit_files;
use crate::apps::store::AppRecord;
use crate::apps::{app_store_err, DEPLOYER_BUILD};
use crate::auth::extract_bearer_token;
use crate::error::{ok_json, ApiError, ApiResult};

/// How often a waiting deployer's question is looked at again.
const DESIRED_POLL: Duration = Duration::from_millis(500);

/// Deployer routes. Registered outside the user authentication layer: each checks its
/// own bearer token.
pub fn routes(router: Router<ApiState>) -> Router<ApiState> {
    crate::apps::preview::deployer_routes(router)
        .route(app_routes::DEPLOYER_DESIRED, get(desired_handler))
        .route(app_routes::DEPLOYER_BUILT, post(built_handler))
        .route(
            app_routes::DEPLOYER_RELEASE_SOURCE,
            get(release_source_handler),
        )
        .route(app_routes::DEPLOYER_OBSERVED, post(observed_handler))
}

fn parse_target(raw: &str) -> Result<Target, ApiError> {
    Target::parse(raw).ok_or_else(|| ApiError::not_found(format!("unknown target `{raw}`")))
}

/// Constant-time check of the target's token. A target without a configured token refuses
/// every call.
pub(crate) fn authorize(
    state: &ApiState,
    headers: &HeaderMap,
    target: Target,
) -> Result<(), ApiError> {
    let source = match target {
        Target::Dev => state.app_settings.deployer_token_dev.as_ref(),
        Target::Prod => state.app_settings.deployer_token_prod.as_ref(),
    };
    let Some(source) = source else {
        return Err(ApiError::unauthorized(format!(
            "no {} deployer token is configured",
            target.as_str()
        )));
    };
    let presented = extract_bearer_token(headers)
        .ok_or_else(|| ApiError::unauthorized("missing deployer token"))?;
    if !source.matches(presented) {
        return Err(ApiError::unauthorized("invalid deployer token"));
    }
    Ok(())
}

fn observed_present(state: ObservedState) -> bool {
    matches!(
        state,
        ObservedState::Serving | ObservedState::Progressing | ObservedState::Failed
    )
}

/// The desired entry for one release on one target, if the deployer must hear about it.
fn desired_entry(
    state: &ApiState,
    app: &AppRecord,
    r: &ReleaseRecord,
    target: Target,
) -> Option<DesiredDeployment> {
    let t = r.target(target);
    let desired = match t.requested {
        RequestedState::Serve if app.state == AppState::Paused => DesiredState::Paused,
        RequestedState::Serve => DesiredState::Serve,
        // Something still runs that should not: remove it explicitly.
        _ if observed_present(t.observed) => DesiredState::Absent,
        _ => return None,
    };
    let host = match (&t.host, target) {
        (Some(host), _) => host.clone(),
        (None, Target::Prod) => state.app_settings.prod_host(&app.slug)?,
        (None, Target::Dev) => {
            tracing::warn!(app_id = %app.id, number = r.number, "review without a host left out of desired");
            return None;
        }
    };
    let (image_digest, build) = match target {
        Target::Prod => (r.image_digest.clone(), None),
        Target::Dev => match (&r.image_digest, r.build) {
            (Some(digest), BuildStatus::Built) => (Some(digest.clone()), None),
            _ => {
                let build = match (
                    r.build_run_id,
                    r.build_run_attempt,
                    r.build_run_state,
                    &r.build_artifact_name,
                ) {
                    (
                        Some(run_id),
                        Some(run_attempt),
                        Some(BuildRunState::Succeeded),
                        Some(name),
                    ) => Some(BuildRef {
                        release_id: r.release_id.clone(),
                        run_id,
                        run_attempt,
                        artifact_name: name.clone(),
                    }),
                    _ => None,
                };
                (None, build)
            }
        },
    };
    if target == Target::Prod && image_digest.is_none() && desired != DesiredState::Absent {
        tracing::warn!(app_id = %app.id, number = r.number, "prod request without a digest left out of desired");
        return None;
    }
    Some(DesiredDeployment {
        app_id: app.id.clone(),
        slug: app.slug.clone(),
        release_number: r.number,
        release_id: r.release_id.clone(),
        source_commit: r.source_commit.clone(),
        repo_id: app.repo_id,
        template: app.template.clone(),
        template_version: r.template_version.clone(),
        revision: t.revision,
        state: desired,
        host,
        image_digest,
        build,
        expires_at: t.expires_at,
    })
}

/// The full desired list of a target.
pub async fn desired_for(state: &ApiState, target: Target) -> Result<DesiredResponse, ApiError> {
    let apps: HashMap<String, AppRecord> = state
        .apps
        .list_apps()
        .await
        .map_err(app_store_err)?
        .into_iter()
        .map(|a| (a.id.clone(), a))
        .collect();
    let releases = state
        .apps
        .list_all_releases()
        .await
        .map_err(app_store_err)?;
    let mut deployments: Vec<DesiredDeployment> = Vec::new();
    for r in &releases {
        let Some(app) = apps.get(&r.app_id) else {
            return Err(ApiError::internal(format!(
                "release {} refers to a missing app",
                r.release_id
            )));
        };
        if let Some(entry) = desired_entry(state, app, r, target) {
            deployments.push(entry);
        }
    }
    if target == Target::Prod {
        // One serving release per app; the store keeps it so, this keeps the contract.
        let mut best: HashMap<String, (u64, u32)> = HashMap::new();
        for d in deployments
            .iter()
            .filter(|d| d.state != DesiredState::Absent)
        {
            let key = (d.revision, d.release_number);
            let entry = best.entry(d.app_id.clone()).or_insert(key);
            if key > *entry {
                *entry = key;
            }
        }
        deployments.retain(|d| {
            d.state == DesiredState::Absent
                || best.get(&d.app_id) == Some(&(d.revision, d.release_number))
        });
    }
    Ok(DesiredResponse {
        target,
        cursor: cursor_of(&deployments)?,
        generated_at: Utc::now(),
        deployments,
    })
}

async fn desired_handler(
    State(state): State<ApiState>,
    Path(target): Path<String>,
    headers: HeaderMap,
    Query(query): Query<DesiredQuery>,
) -> ApiResult<DesiredResponse> {
    let target = parse_target(&target)?;
    authorize(&state, &headers, target)?;
    let until = deadline(query.wait);
    loop {
        let desired = desired_for(&state, target).await?;
        if query.since.as_ref() != Some(&desired.cursor) || Instant::now() >= until {
            return ok_json(desired);
        }
        tokio::time::sleep(DESIRED_POLL).await;
    }
}

async fn built_handler(
    State(state): State<ApiState>,
    Path(target): Path<String>,
    headers: HeaderMap,
    Json(outcome): Json<BuiltOutcome>,
) -> ApiResult<ReleaseView> {
    let target = parse_target(&target)?;
    authorize(&state, &headers, target)?;
    if target != Target::Dev {
        return Err(ApiError::access_denied(
            "only the dev deployer imports builds",
        ));
    }
    ok_json(record_built(&state, outcome).await?)
}

/// The files of a release the dev deployer still has to build, and of no other commit.
async fn release_source_handler(
    State(state): State<ApiState>,
    Path(release_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<SourceSnapshot> {
    authorize(&state, &headers, Target::Dev)?;
    let missing = || ApiError::not_found(format!("release `{release_id}` is not to be built"));
    let release = state
        .apps
        .get_release_by_id(&release_id)
        .await
        .map_err(app_store_err)?
        .filter(|r| {
            r.build == BuildStatus::Running
                && r.build_pipeline_commit.as_deref() == Some(DEPLOYER_BUILD)
        })
        .ok_or_else(missing)?;
    let app = state
        .apps
        .get_app(&release.app_id)
        .await
        .map_err(app_store_err)?
        .ok_or_else(missing)?;
    let files = read_commit_files(&state, app.repo_id, &release.source_commit).await?;
    ok_json(snapshot(release.source_commit, files))
}

/// Records a deployer's full report. Entries the database does not know are kept in the
/// stored report for an administrator and recovery; they are never adopted here.
pub async fn record_observed_report(
    state: &ApiState,
    target: Target,
    report: ObservedReport,
) -> Result<ObservedAck, ApiError> {
    let now = Utc::now();
    state
        .apps
        .save_observed_report(target, &report, now)
        .await
        .map_err(app_store_err)?;
    let mut accepted = 0u32;
    let mut stale = 0u32;
    let mut unknown = Vec::new();
    let mut refused = Vec::new();
    let mut seen: Vec<(String, u32)> = Vec::new();
    for d in &report.deployments {
        let record = state
            .apps
            .get_release(&d.app_id, d.release_number)
            .await
            .map_err(app_store_err)?
            .filter(|r| r.release_id == d.release_id);
        let Some(record) = record else {
            unknown.push(format!("{}#{}", d.app_id, d.release_number));
            continue;
        };
        seen.push((d.app_id.clone(), d.release_number));
        // The deployment must run exactly what the API asked for: this commit, and when
        // it claims an image, this release's image. Serving needs the image.
        let image_matches = match (&d.image_digest, &record.image_digest) {
            (Some(reported), Some(recorded)) => reported == recorded,
            (Some(_), None) => false,
            (None, _) => d.state != ObservedState::Serving,
        };
        if d.source_commit != record.source_commit || !image_matches {
            stale += 1;
            refused.push(json!({
                "app_id": d.app_id,
                "release_number": d.release_number,
                "reason": "different_content",
                "source_commit": d.source_commit,
                "image_digest": d.image_digest,
            }));
            continue;
        }
        // A deployer's message can quote the app's own output.
        let message = d
            .message
            .as_deref()
            .map(crate::apps::releases::bounded_detail);
        let updated = state
            .apps
            .record_observed(
                &record.app_id,
                record.number,
                target,
                ObservedUpdate {
                    revision: d.revision,
                    state: d.state,
                    message,
                    now,
                },
            )
            .await
            .map_err(app_store_err)?;
        match updated {
            ObservedOutcome::Stale => stale += 1,
            // Counted with the stale ones: the protocol's acknowledgement has no other
            // field for reports that were not accepted.
            ObservedOutcome::Refused(reason) => {
                stale += 1;
                refused.push(json!({
                    "app_id": d.app_id,
                    "release_number": d.release_number,
                    "reason": reason,
                    "revision": d.revision,
                    "state": d.state,
                }));
            }
            ObservedOutcome::Recorded(updated) => {
                accepted += 1;
                if target == Target::Prod && updated.prod.observed == ObservedState::Serving {
                    if let Ok(Some(app)) = state.apps.get_app(&updated.app_id).await {
                        publish_live(state, &app, &updated).await;
                    }
                }
            }
        }
    }
    // The report lists every managed deployment: one that was there and is not is gone.
    let releases = state
        .apps
        .list_all_releases()
        .await
        .map_err(app_store_err)?;
    for r in releases {
        let t = r.target(target);
        if !observed_present(t.observed) || seen.contains(&(r.app_id.clone(), r.number)) {
            continue;
        }
        state
            .apps
            .record_observed(
                &r.app_id,
                r.number,
                target,
                ObservedUpdate {
                    revision: t.revision,
                    state: ObservedState::Stopped,
                    message: None,
                    now,
                },
            )
            .await
            .map_err(app_store_err)?;
    }
    if !refused.is_empty() {
        tracing::warn!(
            target = target.as_str(),
            ?refused,
            "deployer reports refused"
        );
        state
            .record_audit(
                &format!("system:deployer-{}", target.as_str()),
                "deployer",
                "app.deployer.refused",
                false,
                json!({ "target": target.as_str(), "deployments": refused }),
            )
            .await;
    }
    if !unknown.is_empty() {
        tracing::warn!(
            target = target.as_str(),
            ?unknown,
            "deployer reports deployments the database does not know; run admin reconcile"
        );
        state
            .record_audit(
                &format!("system:deployer-{}", target.as_str()),
                "deployer",
                "app.deployer.unknown",
                false,
                json!({ "target": target.as_str(), "deployments": unknown }),
            )
            .await;
    }
    Ok(ObservedAck { accepted, stale })
}

async fn observed_handler(
    State(state): State<ApiState>,
    Path(target): Path<String>,
    headers: HeaderMap,
    Json(report): Json<ObservedReport>,
) -> ApiResult<ObservedAck> {
    let target = parse_target(&target)?;
    authorize(&state, &headers, target)?;
    // Revisions are stored as signed 64-bit integers.
    if let Some(d) = report
        .deployments
        .iter()
        .find(|d| d.revision > i64::MAX as u64)
    {
        return Err(ApiError::invalid_input(format!(
            "revision {} of {} release {} is out of range",
            d.revision, d.app_id, d.release_number
        )));
    }
    ok_json(record_observed_report(&state, target, report).await?)
}

/// Deployments in the stored reports that no release record matches.
pub async fn unknown_deployments(state: &ApiState) -> Result<Vec<UnknownDeployment>, ApiError> {
    let mut out = Vec::new();
    for target in [Target::Dev, Target::Prod] {
        let Some((report, received_at)) = state
            .apps
            .get_observed_report(target)
            .await
            .map_err(app_store_err)?
        else {
            continue;
        };
        for d in report.deployments {
            let known = state
                .apps
                .get_release(&d.app_id, d.release_number)
                .await
                .map_err(app_store_err)?
                .is_some_and(|r| r.release_id == d.release_id);
            if !known {
                out.push(UnknownDeployment {
                    target,
                    app_id: d.app_id,
                    release_number: d.release_number,
                    release_id: d.release_id,
                    revision: d.revision,
                    state: d.state,
                    reported_at: received_at,
                });
            }
        }
    }
    Ok(out)
}

/// A deployment a deployer runs that the database has no record of: "needs reconcile".
/// Local to the server; the protocol's admin row has no field for it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnknownDeployment {
    pub target: Target,
    pub app_id: String,
    pub release_number: u32,
    pub release_id: String,
    pub revision: u64,
    pub state: ObservedState,
    pub reported_at: chrono::DateTime<Utc>,
}
