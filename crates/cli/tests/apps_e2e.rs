//! App, deploy, release, access and confirm verbs through the real binary against the mock API.

mod common;

use std::path::Path;
use std::process::Command;

use agent_devbox_protocol::{AccessScope, ExitCode};
use serde_json::Value;
use tempfile::TempDir;

use common::start_mock;

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("{e}: stdout={} stderr={}", self.stdout, self.stderr))
    }
}

async fn run(state: &Path, url: &str, args: &[&str]) -> Out {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-devbox"));
    cmd.env("AGENT_DEVBOX_STATE_DIR", state)
        .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--url", url])
        .args(args);
    let out = tokio::task::spawn_blocking(move || cmd.output().unwrap());
    let out = out.await.unwrap();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    }
}

#[tokio::test]
async fn create_is_idempotent_on_request_id_and_status_reports_next_action() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let create = [
        "--json",
        "app",
        "create",
        "--name",
        "Milestone tracker",
        "--purpose",
        "Track team milestones",
        "--env",
        "fi/web-apps",
        "--request-id",
        "retry-key-0001",
    ];
    let first = run(dir.path(), &mock.url, &create).await;
    assert_eq!(first.code, 0, "{}", first.stderr);
    let v = first.json();
    assert_eq!(v["data"]["created"], true);
    assert_eq!(v["data"]["request_id"], "retry-key-0001");
    let second = run(dir.path(), &mock.url, &create).await.json();
    assert_eq!(second["data"]["created"], false);
    assert_eq!(second["data"]["app"]["id"], v["data"]["app"]["id"]);
    assert_eq!(mock.state.creates.lock().unwrap().len(), 1);

    let generated = run(
        dir.path(),
        &mock.url,
        &[
            "--json",
            "app",
            "create",
            "--name",
            "Other",
            "--purpose",
            "x",
            "--env",
            "fi/web-apps",
        ],
    )
    .await
    .json();
    let id = generated["data"]["request_id"].as_str().unwrap();
    assert_eq!(id.len(), 32);
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));

    let plain = run(dir.path(), &mock.url, &["app", "status", "tracker"]).await;
    assert_eq!(plain.code, 0);
    assert!(plain
        .stdout
        .contains("next: agent-devbox deploy dev tracker"));

    let missing = run(
        dir.path(),
        &mock.url,
        &["--json", "app", "status", "missing"],
    )
    .await;
    assert_eq!(missing.code, ExitCode::NotFound.as_i32());
    assert_eq!(missing.json()["error"]["code"], "not_found");

    let bad = run(dir.path(), &mock.url, &["--json", "app", "status", "../x"]).await;
    assert_eq!(bad.code, ExitCode::Usage.as_i32());
}

#[tokio::test]
async fn deploy_release_and_access_verbs() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let d = dir.path();

    let deploy = run(d, &mock.url, &["--json", "deploy", "dev", "tracker"]).await;
    assert_eq!(deploy.code, 0, "{}", deploy.stderr);
    let v = deploy.json();
    assert_eq!(v["data"]["number"], 3);
    assert_eq!(v["data"]["request_id"].as_str().unwrap().len(), 32);
    assert!(v["data"]["next_action"]
        .as_str()
        .unwrap()
        .contains("--release 3"));
    assert_eq!(
        mock.state.release_requests.lock().unwrap()[0].request_id,
        v["data"]["request_id"].as_str().unwrap()
    );

    let status = run(d, &mock.url, &["deploy", "status", "tracker"]).await;
    assert!(status.stdout.contains("release 3"), "{}", status.stdout);
    assert!(status
        .stdout
        .contains("https://r3-tracker.review.example.com/"));

    let promote = run(d, &mock.url, &["release", "request", "tracker", "3"]).await;
    assert_eq!(promote.code, 0, "{}", promote.stderr);
    assert!(promote.stdout.contains("NOT published"));
    assert!(promote
        .stdout
        .contains("https://devbox.example.com/portal/confirm/cf-release-1"));
    assert!(promote.stdout.contains("Also required, by the approver"));

    let promote_json = run(
        d,
        &mock.url,
        &[
            "--json",
            "release",
            "request",
            "tracker",
            "3",
            "--request-id",
            "promote-0001",
        ],
    )
    .await
    .json();
    assert_eq!(promote_json["data"]["request_id"], "promote-0001");
    assert_eq!(
        promote_json["data"]["confirmation"]["url"],
        "https://devbox.example.com/portal/confirm/cf-release-1"
    );
    assert!(promote_json["data"]["next_action"]
        .as_str()
        .unwrap()
        .contains("Nothing changes until"));

    let not_ready = run(
        d,
        &mock.url,
        &["--json", "release", "request", "tracker", "99"],
    )
    .await;
    assert_eq!(not_ready.code, ExitCode::Conflict.as_i32());
    let v = not_ready.json();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "conflict");
    assert_eq!(v["error"]["details"]["reason"], "build_not_ready");
    // Generated here, sent with the request and given back, so a retry is safe.
    let sent = mock.state.promote_requests.lock().unwrap()[2].clone();
    assert_eq!(v["error"]["details"]["request_id"], sent.request_id);
    let plain = run(d, &mock.url, &["release", "request", "tracker", "99"]).await;
    assert!(
        plain.stderr.contains("error (build_not_ready)") && plain.stderr.contains("--request-id"),
        "{}",
        plain.stderr
    );

    let grant = run(
        d,
        &mock.url,
        &[
            "--json",
            "access",
            "grant",
            "tracker",
            "bob@contoso.com",
            "carol@contoso.com",
        ],
    )
    .await;
    assert_eq!(grant.code, 0, "{}", grant.stderr);
    let v = grant.json();
    assert_eq!(v["data"]["pending"]["confirmation"]["id"], "cf-grant-1");
    assert!(v["data"]["next_action"]
        .as_str()
        .unwrap()
        .contains("Nothing changes until"));
    let revoke = run(
        d,
        &mock.url,
        &[
            "access",
            "revoke",
            "tracker",
            "bob@contoso.com",
            "--review",
            "3",
        ],
    )
    .await;
    assert_eq!(revoke.code, 0);
    assert!(revoke.stdout.contains("removed bob@contoso.com"));
    let reqs = mock.state.access_requests.lock().unwrap().clone();
    assert_eq!(reqs[0].add.len(), 2);
    assert_eq!(reqs[0].scope, AccessScope::Prod);
    assert_eq!(reqs[1].remove, vec!["bob@contoso.com".to_string()]);
    assert_eq!(reqs[1].scope, AccessScope::Review { release: 3 });

    let ambiguous = run(d, &mock.url, &["access", "revoke", "tracker", "Bob"]).await;
    assert_eq!(
        ambiguous.code,
        ExitCode::Usage.as_i32(),
        "{}",
        ambiguous.stderr
    );
    assert!(ambiguous.stderr.contains("error (ambiguous_name)"));
    assert!(ambiguous
        .stderr
        .contains("  Bob (group, directory ID 44444444-4444-4444-4444-444444444444)"));
    assert!(
        ambiguous.stderr.contains("email address"),
        "{}",
        ambiguous.stderr
    );
    let reqs_before_check = mock.state.access_requests.lock().unwrap().len();
    assert_eq!(reqs_before_check, 3);

    let allowed = run(
        d,
        &mock.url,
        &["access", "check", "tracker", "bob@contoso.com"],
    )
    .await;
    assert_eq!(allowed.code, 0);
    let denied = run(
        d,
        &mock.url,
        &[
            "--json",
            "access",
            "check",
            "tracker",
            "dave@contoso.com",
            "--review",
            "3",
        ],
    )
    .await;
    assert_eq!(denied.code, ExitCode::SetupOrAccess.as_i32());
    assert_eq!(denied.json()["data"]["allowed"], false);
    let q = mock.state.access_check_queries.lock().unwrap()[1].clone();
    assert_eq!(q["target"], "review");
    assert_eq!(q["release"], "3");

    let confirm = run(
        d,
        &mock.url,
        &["--json", "confirm", "status", "cf-release-1"],
    )
    .await;
    assert_eq!(confirm.json()["data"]["state"], "pending");
    let history = run(d, &mock.url, &["app", "history", "tracker"]).await;
    assert!(history.stdout.contains("abc1234def"));
}

#[tokio::test]
async fn mutating_verbs_support_dry_run_without_a_server() {
    let dir = TempDir::new().unwrap();
    for args in [
        vec![
            "app",
            "create",
            "--name",
            "A",
            "--purpose",
            "b",
            "--env",
            "fi/web-apps",
        ],
        vec!["app", "restore", "tracker", "abc1234"],
        vec!["deploy", "dev", "tracker", "--commit", "abc1234"],
        vec!["release", "request", "tracker", "3"],
        vec!["release", "rollback", "tracker", "--to", "2"],
        vec!["access", "grant", "tracker", "bob@contoso.com"],
        vec!["access", "revoke", "tracker", "bob@contoso.com"],
        vec!["admin", "pause", "tracker", "--reason", "incident"],
        vec!["admin", "resume", "tracker"],
        vec!["admin", "reconcile"],
        vec!["admin", "reconcile", "--after-restore"],
    ] {
        let mut full = vec!["--json", "--dry-run"];
        full.extend(&args);
        let out = run(dir.path(), "http://127.0.0.1:1", &full).await;
        assert_eq!(out.code, 0, "{args:?}: {}", out.stderr);
        assert_eq!(out.json()["data"]["dry_run"], true, "{args:?}");
        if args[..2] == ["admin", "reconcile"] {
            let after = args.len() == 3;
            assert_eq!(
                out.json()["data"]["path"],
                if after {
                    "/api/v1/admin/reconcile?after_restore=true"
                } else {
                    "/api/v1/admin/reconcile"
                },
                "{args:?}"
            );
        }
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn environments_and_identity() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    let list = run(d, &mock.url, &["env", "list"]).await;
    assert!(
        list.stdout.contains("fi/web-apps  FI web apps"),
        "{}",
        list.stdout
    );
    let allowed = run(d, &mock.url, &["env", "check", "fi/web-apps"]).await;
    assert_eq!(allowed.code, 0, "{}", allowed.stderr);
    let denied = run(d, &mock.url, &["--json", "env", "check", "risk/apps"]).await;
    assert_eq!(denied.code, ExitCode::SetupOrAccess.as_i32());
    let v = denied.json();
    assert_eq!(v["data"]["allowed"], false);
    assert_eq!(v["data"]["missing_groups"][0]["name"], "adb-risk-apps");
    let me = run(d, &mock.url, &["whoami"]).await;
    assert!(me.stdout.contains("alice@contoso.com"), "{}", me.stdout);
    let doctor = run(d, &mock.url, &["--json", "doctor"]).await;
    assert_eq!(
        doctor.json()["data"]["overall_ok"],
        true,
        "{}",
        doctor.stdout
    );
}

#[tokio::test]
async fn a_pending_restore_names_the_reconcile_command() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    let command = "agent-devbox admin reconcile --after-restore";

    let json_out = run(d, &mock.url, &["--json", "app", "status", "restoring"]).await;
    assert_eq!(json_out.code, ExitCode::SetupOrAccess.as_i32());
    let v = json_out.json();
    assert_eq!(v["error"]["details"]["reason"], "restore_pending");
    assert!(v["error"]["hint"].as_str().unwrap().contains(command));
    let plain = run(d, &mock.url, &["app", "status", "restoring"]).await;
    assert!(plain.stderr.contains(command), "{}", plain.stderr);

    let reconcile = run(d, &mock.url, &["--json", "admin", "reconcile"]).await;
    let hint = reconcile.json()["error"]["hint"].clone();
    assert!(hint.as_str().unwrap().contains(command));
    let after = run(
        d,
        &mock.url,
        &["--json", "admin", "reconcile", "--after-restore"],
    )
    .await;
    assert_eq!(after.code, 0, "{}", after.stderr);
    assert_eq!(after.json()["data"]["confirmations_invalidated"], 0);
}
