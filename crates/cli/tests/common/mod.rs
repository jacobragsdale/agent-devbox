//! Shared fixtures: a mock management API for app routes and a fake SSH client that speaks
//! the workspace tool protocol.
#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_devbox_protocol::catalog::{DataClassification, DataTier, DirectoryKind, GroupRef};
use agent_devbox_protocol::{
    AccessChangeRequest, AccessChangeResponse, AccessCheckResponse, AccessListResponse,
    AccessScope, AppCreateRequest, AppCreateResponse, AppHistoryResponse, AppListResponse,
    AppOpenRequest, AppOpenResponse, AppRestoreRequest, AppRestoreResponse, AppRole, AppState,
    AppStatus, AppSummary, BuildStatus, CheckpointView, ConfirmationKind, ConfirmationRequired,
    ConfirmationState, ConfirmationView, DraftView, EditorSession, EnvCheckResponse,
    EnvListResponse, EnvSummary, Envelope, ErrorBody, ErrorCode, GrantView, ObservedState,
    PodStopRequest, PrincipalKind, ReconcileReport, ReleaseCreateRequest, ReleaseListResponse,
    ReleasePromoteRequest, ReleaseView, RequestedState, SshCertResponse, TargetState,
    WorkspaceDesiredState, WorkspaceRuntimeStatus, WorkspaceView, EDITOR_SESSION_HEADER,
};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{TimeZone, Utc};
use serde_json::{json, Value};
use tokio::net::TcpListener;

pub const APP_ID: &str = "k3x9q2m7a1bc";
pub const SLUG: &str = "tracker";
pub const WS_ID: &str = "01j9x7k2ab";
pub const SESSION_ID: &str = "es-test-session-0001";
/// Issued instead of `SESSION_ID` once a test sets `MockState::take_over_session`.
pub const TAKE_OVER_SESSION_ID: &str = "es-test-session-0002";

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

pub fn workspace() -> WorkspaceView {
    WorkspaceView {
        id: WS_ID.into(),
        name: format!("app-{APP_ID}"),
        env_id: "fi/web-apps".into(),
        namespace: "adb-sbu-fi".into(),
        owner_id: "user-0001".into(),
        owner_upn: "alice@contoso.com".into(),
        pinned_digest: "sha256:0000".into(),
        catalog_digest: "sha256:0000".into(),
        image_drift: false,
        generation: 1,
        desired_state: WorkspaceDesiredState::Running,
        status: WorkspaceRuntimeStatus::Running,
        host_alias: format!("adb-{WS_ID}"),
        host_public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFixtureHostKeyOnlyForTests".into(),
        ssh_principal: format!("ws-{WS_ID}-g1"),
        repo_url: None,
        started_at: Some(ts()),
        stop_at: None,
        hard_end: None,
        created_at: ts(),
        app_id: Some(APP_ID.into()),
        held_until: None,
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
        workspace: Some(workspace()),
        disk_state: None,
        editor_session: None,
        held: vec![],
        live: Some(release(2)),
        reviews: vec![],
        prod_viewers: 3,
        pending_confirmations: vec![],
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
    pub open_requests: Mutex<Vec<AppOpenRequest>>,
    pub cert_session_headers: Mutex<Vec<Option<String>>>,
    pub stop_requests: Mutex<Vec<PodStopRequest>>,
    pub access_requests: Mutex<Vec<AccessChangeRequest>>,
    pub release_requests: Mutex<Vec<ReleaseCreateRequest>>,
    pub promote_requests: Mutex<Vec<ReleasePromoteRequest>>,
    pub access_check_queries: Mutex<Vec<HashMap<String, String>>>,
    /// While set, an open without a session or `take_over` gets `writer_session_active`.
    pub writer_active: AtomicBool,
    /// While set, an open with `take_over` gets `TAKE_OVER_SESSION_ID`.
    pub take_over_session: AtomicBool,
    /// While set, renewing a session gets `writer_session_replaced`.
    pub replaced: AtomicBool,
    /// Extra environments with long descriptions, to push `env_list` past its bound.
    pub extra_envs: AtomicUsize,
    pub opens: AtomicUsize,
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

async fn open(
    State(s): S,
    AxumPath(app): AxumPath<String>,
    Json(req): Json<AppOpenRequest>,
) -> Response {
    if !known(&app) {
        return error(
            StatusCode::NOT_FOUND,
            ErrorCode::NotFound,
            "app not found",
            None,
        );
    }
    s.open_requests.lock().unwrap().push(req.clone());
    if s.replaced.load(Ordering::SeqCst) && req.session_id.is_some() && !req.take_over {
        return error(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            "this session was replaced",
            Some("writer_session_replaced"),
        );
    }
    if s.writer_active.load(Ordering::SeqCst) && req.session_id.is_none() && !req.take_over {
        return error(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            "another chat is editing this app",
            Some("writer_session_active"),
        );
    }
    s.opens.fetch_add(1, Ordering::SeqCst);
    let session_id = if req.take_over && s.take_over_session.load(Ordering::SeqCst) {
        TAKE_OVER_SESSION_ID
    } else {
        SESSION_ID
    };
    ok(AppOpenResponse {
        app: app_summary("Milestone tracker"),
        workspace: workspace(),
        editor_session: EditorSession {
            id: session_id.into(),
            holder_upn: "alice@contoso.com".into(),
            expires_at: ts(),
        },
        workspace_created: false,
        draft_commit: "c0ffee1".into(),
    })
}

async fn stop(
    State(s): S,
    AxumPath(_app): AxumPath<String>,
    Json(req): Json<PodStopRequest>,
) -> Response {
    s.stop_requests.lock().unwrap().push(req);
    ok(json!({ "workspace_id": WS_ID, "stopped": true, "disk_state": "clean" }))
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
        workspace_sync_required: true,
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

async fn ssh_cert(State(s): S, headers: HeaderMap, AxumPath(_id): AxumPath<String>) -> Response {
    let session = headers
        .get(EDITOR_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    s.cert_session_headers.lock().unwrap().push(session);
    ok(SshCertResponse {
        certificate: "ssh-ed25519-cert-v01@openssh.com AAAAfixture".into(),
        principal: format!("ws-{WS_ID}-g1"),
        host_alias: format!("adb-{WS_ID}"),
        host_public_key: workspace().host_public_key,
        workspace_id: WS_ID.into(),
        generation: 1,
        expires_at: ts(),
    })
}

fn env(id: &str, name: &str, description: &str) -> EnvSummary {
    let (sbu, _) = id.split_once('/').unwrap();
    EnvSummary {
        id: id.into(),
        sbu: sbu.into(),
        name: name.into(),
        description: description.into(),
        packages: vec!["nodejs".into(), "python3".into()],
        data_tier: DataTier::Api,
        data_classification: DataClassification::Synthetic,
        default_lease_minutes: 240,
        max_lease_minutes: 480,
    }
}

async fn envs(State(s): S) -> Response {
    let mut envs = vec![
        env(
            "fi/web-apps",
            "FI web apps",
            "Small internal web apps for the fixed income desk.",
        ),
        env(
            "risk/data-api",
            "Risk data API",
            "Read-only risk data through the data API.",
        ),
    ];
    for i in 0..s.extra_envs.load(Ordering::SeqCst) {
        envs.push(env(
            &format!("team{i}/apps"),
            &format!("Team {i} apps"),
            &"A long description of what this environment is for. ".repeat(12),
        ));
    }
    ok(EnvListResponse { envs })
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

async fn ws_show() -> Response {
    ok(workspace())
}

pub async fn start_mock() -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let state = Arc::new(MockState::default());
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/v1/apps", get(list).post(create))
        .route("/api/v1/apps/{app}", get(status))
        .route("/api/v1/apps/{app}/open", post(open))
        .route("/api/v1/apps/{app}/stop", post(stop))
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
        .route("/api/v1/envs", get(envs))
        .route("/api/v1/envs/{sbu}/{name}/check", get(env_check))
        .route("/api/v1/admin/reconcile", post(reconcile))
        .route("/api/v1/workspaces/{id}", get(ws_show))
        .route("/api/v1/workspaces/{id}/ssh-cert", post(ssh_cert))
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

// ---------------------------------------------------------------------------------------
// Fake SSH client
// ---------------------------------------------------------------------------------------

const FAKE_SSH: &str = r#"#!/usr/bin/env bash
# Fake SSH client for tests: ignores its arguments and speaks the workspace tool protocol.
log="__LOG__"
dir="__DIR__"
printf 'start pid=%s session=%s url=%s\n' "$$" "${AGENT_DEVBOX_EDITOR_SESSION:-}" "${AGENT_DEVBOX_URL:-}" >> "$log"
if [[ -n "${FAKE_SSH_FAIL:-}" ]]; then
  echo "dev@adb: Permission denied (publickey). session=${AGENT_DEVBOX_EDITOR_SESSION:-}" >&2
  exit 255
fi
proto="${FAKE_SSH_PROTOCOL:-1}"
re_id='"id":([0-9]+)'
re_op='"op":"([a-z_]+)"'
re_path='"path":"([^"]*)"'
re_target='"target":([0-9]+)'
re_rev='"expected_revision":"sha256:r1"'
re_msg='"message":"([a-z-]*)"'
saved() { ok "$1" "{\"kind\":\"saved\",\"status\":\"$2\",\"commit\":\"abc1234def\",\"parent\":\"c0ffee1\",\"saved_at\":\"2026-12-20T00:00:00Z\",\"tree_digest\":\"sha256:t1\",\"rejected\":[$3]}"; }
rejected_many() {
  local out="" i reason
  for ((i = 0; i < 600; i++)); do
    if ((i % 3 == 0)); then reason=secret_detected; else reason=file_too_large; fi
    out+="{\"path\":\"src/generated/very/long/directory/name/component-$i-with-a-long-file-name.tsx\",\"reason\":\"$reason\",\"detail\":\"the file is 700 KB and the limit is 512 KB, so the previously saved version is kept\",\"line\":$i},"
  done
  printf '%s' "${out%,}"
}
out() { printf '%s\n' "$1"; }
ok() { out "{\"id\":$1,\"ok\":true,\"result\":$2}"; }
err() { out "{\"id\":$1,\"ok\":false,\"error\":{\"reason\":\"$2\",\"message\":\"$3\"}}"; }
file() { ok "$1" "{\"kind\":\"file\",\"path\":\"$2\",\"content\":\"$3\",\"revision\":\"$4\",\"total_lines\":1,\"first_line\":1,\"truncated\":false}"; }
while IFS= read -r line; do
  printf 'req %s\n' "$line" >> "$log"
  id=""; op=""; path=""
  [[ $line =~ $re_id ]] && id="${BASH_REMATCH[1]}"
  [[ $line =~ $re_op ]] && op="${BASH_REMATCH[1]}"
  [[ $line =~ $re_path ]] && path="${BASH_REMATCH[1]}"
  case "$op" in
    hello) ok "$id" "{\"kind\":\"hello\",\"protocol\":$proto,\"app_id\":\"k3x9q2m7a1bc\",\"base_commit\":\"c0ffee1\",\"project_root\":\"/work/repo\",\"preview_port\":5173}" ;;
    read)
      case "$path" in
        slow.txt) ( sleep 2; file "$id" slow.txt late sha256:slow ) & ;;
        die.txt) exit 7 ;;
        die-once.txt)
          if [[ ! -e "$dir/died-once" ]]; then : > "$dir/died-once"; exit 7; fi
          file "$id" die-once.txt "second try" sha256:d1 ;;
        env.txt) file "$id" env.txt "${AGENT_DEVBOX_EDITOR_SESSION:-}" sha256:e ;;
        big.txt) file "$id" big.txt "$(head -c 100000 /dev/zero | tr '\0' 'a')" sha256:b ;;
        *) file "$id" "$path" "hello from $path" sha256:r1 ;;
      esac ;;
    write)
      if [[ $path == die.txt ]]; then exit 7; fi
      ok "$id" "{\"kind\":\"written\",\"path\":\"$path\",\"revision\":\"sha256:w1\",\"replacements\":0}" ;;
    edit)
      if [[ $line =~ $re_rev ]]; then
        ok "$id" "{\"kind\":\"written\",\"path\":\"$path\",\"revision\":\"sha256:r2\",\"replacements\":1}"
      else
        err "$id" revision_mismatch "the file changed since it was read"
      fi ;;
    run) ( sleep "${FAKE_RUN_SECS:-1}"; ok "$id" "{\"kind\":\"ran\",\"exit_code\":0,\"stdout\":\"done\",\"stderr\":\"\",\"truncated\":false,\"duration_ms\":10}" ) & ;;
    cancel)
      [[ $line =~ $re_target ]] && target="${BASH_REMATCH[1]}"
      err "$target" cancelled "stopped by request"
      ok "$id" "{\"kind\":\"cancelled\",\"target\":$target}" ;;
    screenshot) ok "$id" "{\"kind\":\"screenshot\",\"mime\":\"image/png\",\"data_b64\":\"iVBORw0KGgo=\",\"width\":800,\"height\":600,\"page_errors\":[\"GET /api/items 500\"]}" ;;
    preview) ok "$id" "{\"kind\":\"preview\",\"running\":true,\"healthy\":true,\"port\":5173}" ;;
    save)
      msg=""
      [[ $line =~ $re_msg ]] && msg="${BASH_REMATCH[1]}"
      case "$msg" in
        reject-two) saved "$id" saved_partial "{\"path\":\".env\",\"reason\":\"secret_detected\",\"detail\":\"looks like a password\",\"line\":3},{\"path\":\"assets/big.bin\",\"reason\":\"file_too_large\",\"detail\":\"2 MB is over the 512 KB limit\"}" ;;
        reject-many) saved "$id" saved_partial "$(rejected_many)" ;;
        frozen) err "$id" dependencies_frozen "package.json changed" ;;
        parent) err "$id" save_parent_mismatch "the draft moved to fedcba9" ;;
        nothing) ok "$id" "{\"kind\":\"synced\",\"commit\":\"fedcba9876\",\"files\":12}" ;;
        reject-overflow) saved "$id" saved_partial "{\"path\":\".env\",\"reason\":\"secret_detected\",\"detail\":\"looks like a password\",\"line\":3},{\"path\":\"assets/big.bin\",\"reason\":\"file_too_large\",\"detail\":\"2 MB is over the 512 KB limit\"},{\"path\":\"... and 1400 more\",\"reason\":\"not_listed\",\"detail\":\"1400 more files were not saved; status lists every path that differs from the saved draft\"}" ;;
        *) saved "$id" saved "" ;;
      esac ;;
    sync) ok "$id" "{\"kind\":\"synced\",\"commit\":\"fedcba9876\",\"files\":12}" ;;
    status)
      # Tests create these files in the fake's directory to change the answer.
      behind=false; dirty=false; draft=""
      if [[ -e "$dir/behind" ]]; then behind=true; draft=",\"draft_commit\":\"fedcba9876\""; fi
      if [[ -e "$dir/dirty" ]]; then dirty=true; fi
      ok "$id" "{\"kind\":\"status\",\"app_id\":\"k3x9q2m7a1bc\",\"base_commit\":\"abc1234def\",\"dirty\":$dirty,\"changed\":[],\"tree_digest\":\"sha256:t1\",\"behind\":$behind$draft}" ;;
    check) ok "$id" "{\"kind\":\"checked\",\"passed\":true,\"checks\":[{\"name\":\"typecheck\",\"passed\":true}]}" ;;
    *) err "$id" invalid_input "unknown op" ;;
  esac
done
"#;

/// Writes the fake SSH client into `dir`, logging to `dir/ssh.log`.
#[cfg(unix)]
pub fn fake_ssh(dir: &Path) -> PathBuf {
    fake_ssh_with(dir, &[])
}

/// Like `fake_ssh`, with environment baked into the script (tests must not mutate the
/// process environment while other tests spawn children).
#[cfg(unix)]
pub fn fake_ssh_with(dir: &Path, env: &[(&str, &str)]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-ssh");
    let exports: String = env
        .iter()
        .map(|(k, v)| format!("export {k}='{v}'\n"))
        .collect();
    let body = FAKE_SSH
        .replacen("log=", &format!("{exports}log="), 1)
        .replace("__LOG__", &dir.join("ssh.log").to_string_lossy())
        .replace("__DIR__", &dir.to_string_lossy());
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A thread forked elsewhere while the file was open for writing would make exec fail
    // with ETXTBSY until that child execs; give it time.
    std::thread::sleep(Duration::from_millis(100));
    path
}

pub fn ssh_log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("ssh.log")).unwrap_or_default()
}

/// True while the process exists and is not a zombie. Checks one exact PID.
pub fn pid_alive(pid: u32) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    out.status.success() && !stat.is_empty() && !stat.starts_with('Z')
}

pub async fn wait_gone(pid: u32) -> bool {
    for _ in 0..60 {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}
