//! Identity, `doctor` and the administrator's commands, through the real binary.

use std::collections::HashMap;
use std::process::{Command, Output};

use agent_devbox_protocol::{ExitCode, ReconcileReport};
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tempfile::TempDir;

/// A service restored from a backup: it says who you are, and reconciles. The rest waits.
async fn restored_service() -> String {
    async fn pending() -> Response {
        let error = json!({
            "code": "setup_required", "message": "a restored backup has not been reconciled",
            "details": { "reason": "restore_pending" },
        });
        let body = Json(json!({ "ok": false, "error": error }));
        (StatusCode::SERVICE_UNAVAILABLE, body).into_response()
    }
    async fn reconcile(Query(q): Query<HashMap<String, String>>) -> Response {
        if q.get("after_restore").is_some_and(|v| v == "true") {
            return Json(json!({ "ok": true, "data": ReconcileReport::default() })).into_response();
        }
        pending().await
    }
    let me = json!({
        "principal_id": "user-0001", "upn": "alice@contoso.com", "display_name": "Alice",
        "directory": "entra", "groups": [], "checked_at": "2026-12-20T09:00:00Z",
    });
    let answer =
        |data: Value| get(move || async move { Json(json!({ "ok": true, "data": data })) });
    let app = Router::new()
        .route("/healthz", answer(json!({ "status": "ok" })))
        .route("/api/v1/whoami", answer(me))
        .route("/api/v1/admin/reconcile", post(reconcile))
        .fallback(pending);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

async fn run(state: &TempDir, url: &str, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-devbox"));
    cmd.env("AGENT_DEVBOX_STATE_DIR", state.path())
        .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .current_dir(state.path())
        .args(["--url", url])
        .args(args);
    let out = tokio::task::spawn_blocking(move || cmd.output().unwrap());
    out.await.unwrap()
}

fn text(out: &[u8]) -> &str {
    std::str::from_utf8(out).unwrap()
}

fn parsed(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

#[tokio::test]
async fn identity_and_doctor() {
    let (url, dir) = (restored_service().await, TempDir::new().unwrap());
    let me = run(&dir, &url, &["whoami"]).await;
    assert!(text(&me.stdout).contains("alice@contoso.com"), "{me:?}");
    let doctor = parsed(&run(&dir, &url, &["--json", "doctor"]).await);
    assert_eq!(doctor["data"]["overall_ok"], true, "{doctor}");
}

#[tokio::test]
async fn a_pending_restore_names_the_reconcile_command() {
    let (url, dir) = (restored_service().await, TempDir::new().unwrap());
    let command = "agent-devbox admin reconcile --after-restore";

    let status = run(&dir, &url, &["--json", "status", "tracker"]).await;
    assert_eq!(
        status.status.code(),
        Some(ExitCode::SetupOrAccess.as_i32()),
        "{status:?}"
    );
    let v = parsed(&status);
    assert_eq!(v["error"]["details"]["reason"], "restore_pending");
    assert!(v["error"]["hint"].as_str().unwrap().contains(command));
    let plain = run(&dir, &url, &["admin", "reconcile"]).await;
    assert!(text(&plain.stderr).contains(command), "{plain:?}");

    let after = ["--json", "admin", "reconcile", "--after-restore"];
    let after = run(&dir, &url, &after).await;
    assert!(after.status.success(), "{after:?}");
    assert_eq!(parsed(&after)["data"]["confirmations_invalidated"], 0);
}

#[tokio::test]
async fn admin_changes_support_dry_run_without_a_server() {
    let dir = TempDir::new().unwrap();
    for (args, path) in [
        (
            &["pause", "tracker", "--reason", "incident"][..],
            "apps/tracker/pause",
        ),
        (&["resume", "tracker"], "apps/tracker/resume"),
        (&["reconcile"], "reconcile"),
        (
            &["reconcile", "--after-restore"],
            "reconcile?after_restore=true",
        ),
    ] {
        let full = [&["--json", "--dry-run", "admin"], args].concat();
        let out = run(&dir, "http://127.0.0.1:1", &full).await;
        assert!(out.status.success(), "{args:?}: {out:?}");
        let v = parsed(&out);
        assert_eq!(v["data"]["dry_run"], true, "{args:?}");
        assert_eq!(v["data"]["path"], format!("/api/v1/admin/{path}"));
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
