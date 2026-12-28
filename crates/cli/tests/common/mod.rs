//! A mock management API for the app routes.
#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use agent_devbox_protocol::{
    AccessChangeRequest, AccessChangeResponse, AccessCheckResponse, AccessListResponse,
    AccessScope, AccessSpec, AppCreateRequest, AppCreateResponse, AppHistoryResponse,
    AppListResponse, AppRestoreRequest, AppRestoreResponse, AppRole, AppState, AppStatus,
    AppSummary, BuildStatus, CheckpointView, ConfirmationKind, ConfirmationRequired,
    ConfirmationState, ConfirmationView, DirectoryKind, DraftView, EnvCheckResponse,
    EnvListResponse, EnvSpec, Envelope, ErrorBody, ErrorCode, GrantView, GroupRef, ObservedState,
    PrincipalKind, ReconcileReport, ReleaseCreateRequest, ReleaseListResponse,
    ReleasePromoteRequest, ReleaseView, RequestedState, TargetState, WhoamiResponse,
};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{TimeZone, Utc};
use serde_json::{json, Value};
use tokio::net::TcpListener;

pub const APP_ID: &str = "k3x9q2m7a1bc";
pub const SLUG: &str = "tracker";

fn ts() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap()
}

pub fn app_summary(name: &str) -> AppSummary {
    AppSummary {
        id: APP_ID.into(),
        slug: SLUG.into(),
        name: name.into(),
        purpose: "Track team milestones".into(),
        sbu: "fi".into(),
        env_id: "fi/web-apps".into(),
        owner_id: "user-0001".into(),
        owner_upn: "alice@contoso.com".into(),
        state: AppState::Active,
        template: "react-fastapi".into(),
        template_version: "1".into(),
        live_release: Some(2),
        prod_url: Some("https://tracker.apps.example.com/".into()),
        draft_saved_at: Some(ts()),
        created_at: ts(),
    }
}

fn target(requested: RequestedState, observed: ObservedState, url: Option<&str>) -> TargetState {
    TargetState {
        requested,
        observed,
        revision: 1,
        url: url.map(str::to_string),
        expires_at: None,
        observed_at: None,
        message: None,
    }
}

pub fn release(number: u32) -> ReleaseView {
    ReleaseView {
        app_id: APP_ID.into(),
        number,
        release_id: format!("rel-{number}"),
        source_commit: "abc1234def".into(),
        build: BuildStatus::Built,
        build_run_id: Some(42),
        build_message: None,
        image_digest: Some("sha256:1111".into()),
        dev: target(
            RequestedState::Serve,
            ObservedState::Serving,
            Some("https://r3-tracker.review.example.com/"),
        ),
        prod: target(RequestedState::None, ObservedState::Unknown, None),
        owner_confirmed_at: None,
        created_by_upn: "alice@contoso.com".into(),
        created_at: ts(),
    }
}

pub fn confirmation(kind: ConfirmationKind, id: &str) -> ConfirmationView {
    ConfirmationView {
        id: id.into(),
        app_id: APP_ID.into(),
        kind,
        state: ConfirmationState::Pending,
        required_role: AppRole::Owner,
        summary: "Publish release 3 of Milestone tracker".into(),
        url: format!("https://devbox.example.com/portal/confirm/{id}"),
        expires_at: ts(),
        decided_by_upn: None,
        decided_at: None,
    }
}

fn status_view() -> AppStatus {
    AppStatus {
        app: app_summary("Milestone tracker"),
        draft: DraftView {
            commit: "abc1234def".into(),
            saved_at: ts(),
            message: Some("Add owner column".into()),
            ahead_of_latest_release: true,
        },
        live: Some(release(2)),
        reviews: vec![],
        prod_viewers: 3,
        pending_confirmations: vec![],
        preview: None,
        brief: Some("# Milestone tracker".into()),
        summary: "Milestone tracker has saved changes that are not in a release yet.".into(),
        next_action: "agent-devbox deploy dev tracker".into(),
    }
}

fn error(status: StatusCode, code: ErrorCode, message: &str, reason: Option<&str>) -> Response {
    let body = ErrorBody {
        code,
        message: message.into(),
        hint: None,
        details: reason.map(|r| json!({ "reason": r })),
    };
    (status, Json(Envelope::<Value>::err_full(body))).into_response()
}

fn ok<T: serde::Serialize>(data: T) -> Response {
    Json(Envelope::ok(data)).into_response()
}

#[derive(Default)]
pub struct MockState {
    pub creates: Mutex<HashMap<String, AppCreateResponse>>,
    pub access_requests: Mutex<Vec<AccessChangeRequest>>,
    pub release_requests: Mutex<Vec<ReleaseCreateRequest>>,
    pub promote_requests: Mutex<Vec<ReleasePromoteRequest>>,
    pub access_check_queries: Mutex<Vec<HashMap<String, String>>>,
}

pub struct Mock {
    pub url: String,
    pub state: Arc<MockState>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

type S = State<Arc<MockState>>;

fn known(app: &str) -> bool {
    app == APP_ID || app == SLUG
}

async fn create(State(s): S, Json(req): Json<AppCreateRequest>) -> Response {
    let mut creates = s.creates.lock().unwrap();
    if let Some(prev) = creates.get(&req.request_id) {
        let mut again = prev.clone();
        again.created = false;
        return ok(again);
    }
    let resp = AppCreateResponse {
        app: app_summary(&req.name),
        created: true,
        draft_commit: "c0ffee1".into(),
    };
    creates.insert(req.request_id.clone(), resp.clone());
    ok(resp)
}

async fn list(Query(q): Query<HashMap<String, String>>) -> Response {
    let apps = match q.get("query") {
        Some(query) if !SLUG.contains(query.as_str()) => vec![],
        _ => vec![app_summary("Milestone tracker")],
    };
    ok(AppListResponse { apps })
}

fn restore_pending() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::SetupRequired,
        "a restored backup has not been reconciled",
        Some("restore_pending"),
    )
}

async fn status(AxumPath(app): AxumPath<String>) -> Response {
    if app == "restoring" {
        return restore_pending();
    }
    if !known(&app) {
        return error(
            StatusCode::NOT_FOUND,
            ErrorCode::NotFound,
            "app not found",
            None,
        );
    }
    ok(status_view())
}

async fn history() -> Response {
    ok(AppHistoryResponse {
        checkpoints: vec![CheckpointView {
            commit: "abc1234def".into(),
            message: "Add owner column".into(),
            saved_at: ts(),
            author_upn: "alice@contoso.com".into(),
            releases: vec![2],
        }],
    })
}

async fn restore(Json(req): Json<AppRestoreRequest>) -> Response {
    ok(AppRestoreResponse {
        draft: DraftView {
            commit: "fedcba9876".into(),
            saved_at: ts(),
            message: None,
            ahead_of_latest_release: true,
        },
        restored_from: req.commit,
    })
}

async fn releases_get() -> Response {
    ok(ReleaseListResponse {
        releases: vec![release(2), release(3)],
    })
}

async fn releases_post(State(s): S, Json(req): Json<ReleaseCreateRequest>) -> Response {
    s.release_requests.lock().unwrap().push(req);
    let mut r = release(3);
    r.build = BuildStatus::Dispatched;
    ok(r)
}

async fn release_get(AxumPath((_app, number)): AxumPath<(String, u32)>) -> Response {
    ok(release(number))
}

async fn promote(
    State(s): S,
    AxumPath((_app, number)): AxumPath<(String, u32)>,
    Json(req): Json<ReleasePromoteRequest>,
) -> Response {
    s.promote_requests.lock().unwrap().push(req);
    if number == 99 {
        return error(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            "release 99 has not finished building",
            Some("build_not_ready"),
        );
    }
    let mut approver = confirmation(ConfirmationKind::AudienceApproval, "cf-approver-2");
    approver.required_role = AppRole::Approver;
    ok(ConfirmationRequired {
        confirmation: confirmation(ConfirmationKind::Release, "cf-release-1"),
        also_required: vec![approver],
    })
}

async fn rollback() -> Response {
    ok(ConfirmationRequired {
        confirmation: confirmation(ConfirmationKind::Rollback, "cf-rollback-1"),
        also_required: vec![],
    })
}

fn grant(name: &str) -> GrantView {
    GrantView {
        principal_kind: PrincipalKind::User,
        principal_id: "22222222-2222-2222-2222-222222222222".into(),
        display_name: name.into(),
        scope: AccessScope::Prod,
        expires_at: None,
        granted_by_upn: "alice@contoso.com".into(),
        granted_at: ts(),
    }
}

async fn access_get() -> Response {
    ok(AccessListResponse {
        app_id: APP_ID.into(),
        owner_upn: "alice@contoso.com".into(),
        access_revision: 4,
        grants: vec![grant("Bob")],
    })
}

async fn access_post(State(s): S, Json(req): Json<AccessChangeRequest>) -> Response {
    s.access_requests.lock().unwrap().push(req.clone());
    if req.remove.iter().any(|r| r == "Bob") {
        let body = ErrorBody {
            code: ErrorCode::InvalidInput,
            message: "`Bob` matches 2 grants; name the one to remove by its UPN or directory ID"
                .into(),
            hint: None,
            details: Some(json!({
                "reason": "ambiguous_name",
                "candidates": [
                    { "principal_id": "22222222-2222-2222-2222-222222222222", "kind": "user", "display_name": "Bob" },
                    { "principal_id": "44444444-4444-4444-4444-444444444444", "kind": "group", "display_name": "Bob" },
                ],
            })),
        };
        return (
            StatusCode::BAD_REQUEST,
            Json(Envelope::<Value>::err_full(body)),
        )
            .into_response();
    }
    ok(AccessChangeResponse {
        access_revision: 5,
        removed: req.remove.iter().map(|r| grant(r)).collect(),
        still_allowed_via: vec![],
        withdrawn: vec![],
        pending: (!req.add.is_empty()).then(|| ConfirmationRequired {
            confirmation: confirmation(ConfirmationKind::Grant, "cf-grant-1"),
            also_required: vec![],
        }),
    })
}

async fn access_check(State(s): S, Query(q): Query<HashMap<String, String>>) -> Response {
    s.access_check_queries.lock().unwrap().push(q.clone());
    let principal = q.get("principal").cloned().unwrap_or_default();
    let allowed = principal == "bob@contoso.com";
    ok(AccessCheckResponse {
        principal_id: "22222222-2222-2222-2222-222222222222".into(),
        display_name: principal,
        scope: AccessScope::Prod,
        allowed,
        via: vec![if allowed { "direct grant" } else { "no grant" }.into()],
    })
}

async fn confirmation_get(AxumPath(id): AxumPath<String>) -> Response {
    ok(confirmation(ConfirmationKind::Release, &id))
}

async fn whoami() -> Response {
    ok(WhoamiResponse {
        principal_id: "user-0001".into(),
        upn: "alice@contoso.com".into(),
        display_name: "Alice".into(),
        directory: DirectoryKind::Entra,
        groups: vec![],
        checked_at: ts(),
    })
}

async fn envs() -> Response {
    ok(EnvListResponse {
        envs: vec![EnvSpec {
            id: "fi/web-apps".into(),
            sbu: "fi".into(),
            name: "FI web apps".into(),
            description: "Small internal web apps for the fixed income desk.".into(),
            owners: vec![],
            access: AccessSpec {
                directory: DirectoryKind::Entra,
                required_groups: vec![],
                request_url: "https://access.example.com/request".into(),
                request_instructions: "Ask your manager.".into(),
            },
        }],
    })
}

async fn env_check(AxumPath((sbu, name)): AxumPath<(String, String)>) -> Response {
    let allowed = sbu == "fi" && name == "web-apps";
    let group = GroupRef {
        id: "33333333-3333-3333-3333-333333333333".into(),
        name: format!("adb-{sbu}-{name}"),
    };
    ok(EnvCheckResponse {
        env_id: format!("{sbu}/{name}"),
        allowed,
        directory: DirectoryKind::Entra,
        matched_groups: if allowed { vec![group.clone()] } else { vec![] },
        missing_groups: if allowed { vec![] } else { vec![group] },
        request_url: "https://access.example.com/request".into(),
        request_instructions: "Ask your manager to approve the group request.".into(),
        checked_at: ts(),
    })
}

async fn reconcile(Query(q): Query<HashMap<String, String>>) -> Response {
    if q.get("after_restore").map(String::as_str) == Some("true") {
        return ok(ReconcileReport::default());
    }
    restore_pending()
}

pub async fn start_mock() -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let state = Arc::new(MockState::default());
    let app = Router::new()
        .route(
            "/healthz",
            get(|| async { r#"{"ok":true,"data":{"status":"ok"}}"# }),
        )
        .route("/api/v1/apps", get(list).post(create))
        .route("/api/v1/apps/{app}", get(status))
        .route("/api/v1/apps/{app}/history", get(history))
        .route("/api/v1/apps/{app}/restore", post(restore))
        .route(
            "/api/v1/apps/{app}/releases",
            get(releases_get).post(releases_post),
        )
        .route("/api/v1/apps/{app}/releases/{number}", get(release_get))
        .route(
            "/api/v1/apps/{app}/releases/{number}/promote",
            post(promote),
        )
        .route("/api/v1/apps/{app}/rollback", post(rollback))
        .route(
            "/api/v1/apps/{app}/access",
            get(access_get).post(access_post),
        )
        .route("/api/v1/apps/{app}/access/check", get(access_check))
        .route("/api/v1/confirmations/{id}", get(confirmation_get))
        .route("/api/v1/whoami", get(whoami))
        .route("/api/v1/envs", get(envs))
        .route("/api/v1/envs/{sbu}/{name}/check", get(env_check))
        .route("/api/v1/admin/reconcile", post(reconcile))
        .with_state(state.clone());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Mock {
        url: format!("http://{addr}"),
        state,
        handle,
    }
}
