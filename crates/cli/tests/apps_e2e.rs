//! App, deploy, release, access and confirm verbs through the real binary against the mock API.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;

use agent_devbox_protocol::{AccessScope, ExitCode};
use serde_json::Value;
use tempfile::TempDir;

use common::{start_mock, APP_ID, SESSION_ID};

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

async fn run(state: &Path, url: &str, args: &[&str], env: &[(&str, PathBuf)]) -> Out {
    let state = state.to_path_buf();
    let url = url.to_string();
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let env: Vec<(String, PathBuf)> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-devbox"));
        cmd.env("AGENT_DEVBOX_STATE_DIR", &state)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("AGENT_DEVBOX_SSH")
            .env_remove("AGENT_DEVBOX_EDITOR_SESSION")
            .args(["--url", &url])
            .args(&args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        Out {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        }
    })
    .await
    .unwrap()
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
    let first = run(dir.path(), &mock.url, &create, &[]).await;
    assert_eq!(first.code, 0, "{}", first.stderr);
    let v = first.json();
    assert_eq!(v["data"]["created"], true);
    assert_eq!(v["data"]["request_id"], "retry-key-0001");
    let second = run(dir.path(), &mock.url, &create, &[]).await.json();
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
        &[],
    )
    .await
    .json();
    let id = generated["data"]["request_id"].as_str().unwrap();
    assert_eq!(id.len(), 32);
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));

    let plain = run(dir.path(), &mock.url, &["app", "status", "tracker"], &[]).await;
    assert_eq!(plain.code, 0);
    assert!(plain
        .stdout
        .contains("next: agent-devbox deploy dev tracker"));

    let missing = run(
        dir.path(),
        &mock.url,
        &["--json", "app", "status", "missing"],
        &[],
    )
    .await;
    assert_eq!(missing.code, ExitCode::NotFound.as_i32());
    assert_eq!(missing.json()["error"]["code"], "not_found");

    let bad = run(
        dir.path(),
        &mock.url,
        &["--json", "app", "status", "../x"],
        &[],
    )
    .await;
    assert_eq!(bad.code, ExitCode::Usage.as_i32());
}

#[tokio::test]
async fn open_stores_the_writer_session_and_keeps_it_out_of_output() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let out = run(
        dir.path(),
        &mock.url,
        &["--json", "app", "open", "tracker"],
        &[],
    )
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(!out.stdout.contains(SESSION_ID), "{}", out.stdout);
    let v = out.json();
    assert_eq!(
        v["data"]["editor_session"]["holder_upn"],
        "alice@contoso.com"
    );
    assert!(v["data"]["editor_session"].get("id").is_none());
    assert_eq!(v["data"]["app"]["id"], APP_ID);
    let cfg = v["data"]["ssh_config_path"].as_str().unwrap();
    assert!(std::fs::read_to_string(cfg)
        .unwrap()
        .contains("Host adb-01j9x7k2ab"));
    assert_eq!(
        mock.state.cert_session_headers.lock().unwrap().as_slice(),
        &[Some(SESSION_ID.to_string())]
    );
    let store = std::fs::read_to_string(dir.path().join("apps/sessions.json")).unwrap();
    assert!(store.contains(SESSION_ID));

    // The next open renews this terminal's session instead of asking for a new one.
    run(
        dir.path(),
        &mock.url,
        &["--json", "app", "open", "tracker"],
        &[],
    )
    .await;
    let reqs = mock.state.open_requests.lock().unwrap().clone();
    assert_eq!(reqs[0].session_id, None);
    assert_eq!(reqs[1].session_id.as_deref(), Some(SESSION_ID));
}

#[tokio::test]
async fn deploy_release_and_access_verbs() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let d = dir.path();

    let deploy = run(d, &mock.url, &["--json", "deploy", "dev", "tracker"], &[]).await;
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

    let status = run(d, &mock.url, &["deploy", "status", "tracker"], &[]).await;
    assert!(status.stdout.contains("release 3"), "{}", status.stdout);
    assert!(status
        .stdout
        .contains("https://r3-tracker.review.example.com/"));

    let promote = run(d, &mock.url, &["release", "request", "tracker", "3"], &[]).await;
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
        &[],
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
        .contains("only after confirmation"));

    let not_ready = run(
        d,
        &mock.url,
        &["--json", "release", "request", "tracker", "99"],
        &[],
    )
    .await;
    assert_eq!(not_ready.code, ExitCode::ConflictOrQuota.as_i32());
    let v = not_ready.json();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "conflict");
    assert_eq!(v["error"]["details"]["reason"], "build_not_ready");
    let plain = run(d, &mock.url, &["release", "request", "tracker", "99"], &[]).await;
    assert!(
        plain.stderr.contains("error (build_not_ready)"),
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
        &[],
    )
    .await;
    assert_eq!(grant.code, 0, "{}", grant.stderr);
    let v = grant.json();
    assert_eq!(v["data"]["pending"]["confirmation"]["id"], "cf-grant-1");
    assert!(v["data"]["next_action"]
        .as_str()
        .unwrap()
        .contains("Nobody is added"));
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
        &[],
    )
    .await;
    assert_eq!(revoke.code, 0);
    assert!(revoke.stdout.contains("removed bob@contoso.com"));
    let reqs = mock.state.access_requests.lock().unwrap().clone();
    assert_eq!(reqs[0].add.len(), 2);
    assert_eq!(reqs[0].scope, AccessScope::Prod);
    assert_eq!(reqs[1].remove, vec!["bob@contoso.com".to_string()]);
    assert_eq!(reqs[1].scope, AccessScope::Review { release: 3 });

    let ambiguous = run(d, &mock.url, &["access", "revoke", "tracker", "Bob"], &[]).await;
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
        &[],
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
        &[],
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
        &[],
    )
    .await;
    assert_eq!(confirm.json()["data"]["state"], "pending");
    let history = run(d, &mock.url, &["app", "history", "tracker"], &[]).await;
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
        vec!["app", "open", "tracker", "--take-over"],
        vec!["app", "save", "tracker", "--message", "m"],
        vec!["app", "check", "tracker"],
        vec!["app", "preview", "tracker", "--stop"],
        vec!["app", "restore", "tracker", "abc1234"],
        vec!["app", "stop", "tracker"],
        vec!["app", "sync", "tracker", "--force"],
        vec!["deploy", "dev", "tracker", "--commit", "abc1234"],
        vec!["release", "request", "tracker", "3"],
        vec!["release", "rollback", "tracker", "--to", "2"],
        vec!["access", "grant", "tracker", "bob@contoso.com"],
        vec!["access", "revoke", "tracker", "bob@contoso.com"],
        vec!["admin", "pause", "tracker", "--reason", "incident"],
        vec!["admin", "resume", "tracker"],
        vec![
            "admin",
            "held-release",
            "01j9x7k2ab",
            "--action",
            "extend",
            "--days",
            "7",
            "--reason",
            "owner away",
        ],
        vec!["admin", "reconcile"],
        vec!["admin", "reconcile", "--after-restore"],
    ] {
        let mut full = vec!["--json", "--dry-run"];
        full.extend(&args);
        let out = run(dir.path(), "http://127.0.0.1:1", &full, &[]).await;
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
    assert!(!dir.path().join("ssh").exists());
    assert!(!dir.path().join("apps").exists());
}

#[tokio::test]
async fn a_pending_restore_names_the_reconcile_command() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    let next = "agent-devbox admin reconcile --after-restore";

    let json_out = run(d, &mock.url, &["--json", "app", "status", "restoring"], &[]).await;
    assert_eq!(json_out.code, ExitCode::SetupOrAccess.as_i32());
    let v = json_out.json();
    assert_eq!(v["error"]["details"]["reason"], "restore_pending");
    assert_eq!(v["error"]["details"]["next_action"], next);
    let plain = run(d, &mock.url, &["app", "status", "restoring"], &[]).await;
    assert!(
        plain.stderr.contains(&format!("next: {next}")),
        "{}",
        plain.stderr
    );

    let reconcile = run(d, &mock.url, &["--json", "admin", "reconcile"], &[]).await;
    assert_eq!(reconcile.json()["error"]["details"]["next_action"], next);
    let after = run(
        d,
        &mock.url,
        &["--json", "admin", "reconcile", "--after-restore"],
        &[],
    )
    .await;
    assert_eq!(after.code, 0, "{}", after.stderr);
    assert_eq!(after.json()["data"]["confirmations_invalidated"], 0);
}

#[cfg(unix)]
mod with_fake_ssh {
    use super::*;
    use agent_devbox_protocol::MAX_STDOUT_BYTES;
    use common::{fake_ssh, ssh_log};

    #[tokio::test]
    async fn save_names_refused_files_within_the_stdout_bound() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let env = [("AGENT_DEVBOX_SSH", fake_ssh(dir.path()))];
        let d = dir.path();

        let two = run(
            d,
            &mock.url,
            &["app", "save", "tracker", "--message", "reject-two"],
            &env,
        )
        .await;
        assert_eq!(two.code, 0, "{}", two.stderr);
        assert!(two.stdout.contains("saved except refused files"));
        assert!(two
            .stdout
            .contains("refused .env:3 (secret_detected): looks like a password"));
        assert!(two
            .stdout
            .contains("refused assets/big.bin (file_too_large)"));
        assert!(two.stdout.contains("next: Fix or remove the refused files"));

        let many = run(
            d,
            &mock.url,
            &["app", "save", "tracker", "--message", "reject-many"],
            &env,
        )
        .await;
        assert_eq!(many.code, 0, "{}", many.stderr);
        assert!(
            many.stdout.len() <= MAX_STDOUT_BYTES,
            "{} bytes",
            many.stdout.len()
        );
        assert!(many.stdout.contains("refused src/generated/very/long/directory/name/component-0-with-a-long-file-name.tsx:0 (secret_detected)"));
        assert!(many.stdout.contains(
            "more refused files (all refused files by reason: file_too_large 400, secret_detected 200)"
        ));
        assert!(many.stdout.contains("\nnext: "));

        let json_many = run(
            d,
            &mock.url,
            &[
                "--json",
                "app",
                "save",
                "tracker",
                "--message",
                "reject-many",
            ],
            &env,
        )
        .await;
        assert!(json_many.stdout.len() <= MAX_STDOUT_BYTES);
        let v = json_many.json();
        assert!(
            v["data"].get("spill_path").is_none(),
            "summary must fit without spilling"
        );
        assert_eq!(v["data"]["rejected_count"], 600);
        let listed = v["data"]["rejected"].as_array().unwrap().len() as u64;
        assert_eq!(
            listed + v["data"]["rejected_not_listed"].as_u64().unwrap(),
            600
        );
    }

    #[tokio::test]
    async fn save_and_stop_accept_a_sync_when_there_is_nothing_to_save() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let env = [("AGENT_DEVBOX_SSH", fake_ssh(dir.path()))];
        let d = dir.path();

        let save = run(
            d,
            &mock.url,
            &["app", "save", "tracker", "--message", "nothing"],
            &env,
        )
        .await;
        assert_eq!(save.code, 0, "{}", save.stderr);
        assert!(save.stdout.contains(
            "nothing to save: tracker had no edits of its own and now holds saved draft fedcba9876 (12 files)"
        ));

        let overflow = run(
            d,
            &mock.url,
            &["app", "save", "tracker", "--message", "reject-overflow"],
            &env,
        )
        .await;
        assert!(overflow.stdout.contains("refused .env:3 (secret_detected)"));
        assert!(overflow.stdout.contains(
            "…and 1400 more refused files the workspace did not list; they still differ from the saved draft"
        ));
        assert!(
            !overflow.stdout.contains("not_listed"),
            "{}",
            overflow.stdout
        );

        let stop = run(
            d,
            &mock.url,
            &["--json", "app", "stop", "tracker", "--message", "nothing"],
            &env,
        )
        .await;
        assert_eq!(stop.code, 0, "{}", stop.stderr);
        let v = stop.json();
        assert_eq!(v["data"]["synced"]["commit"], "fedcba9876");
        assert_eq!(v["data"]["unsaved_work"], false);
        assert!(v["data"].get("save_error").is_none());
        let stops = mock.state.stop_requests.lock().unwrap().clone();
        assert_eq!(stops[0].tree_digest.as_deref(), Some("sha256:t1"));
        let plain = run(
            d,
            &mock.url,
            &["app", "stop", "tracker", "--message", "nothing"],
            &env,
        )
        .await;
        assert!(
            plain.stdout.starts_with(
                "nothing to save (tracker holds saved draft fedcba9876); stopped tracker"
            ),
            "{}",
            plain.stdout
        );
    }

    #[tokio::test]
    async fn reasons_exit_and_read_the_same_from_the_server_or_the_helper() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let env = [("AGENT_DEVBOX_SSH", fake_ssh(dir.path()))];
        let d = dir.path();
        let conflict = ExitCode::ConflictOrQuota.as_i32();

        let frozen = run(
            d,
            &mock.url,
            &["--json", "app", "save", "tracker", "--message", "frozen"],
            &env,
        )
        .await;
        assert_eq!(frozen.code, conflict);
        let v = frozen.json();
        assert_eq!(v["error"]["details"]["reason"], "dependencies_frozen");
        assert!(v["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("lockfiles cannot change"));

        let parent = run(
            d,
            &mock.url,
            &["app", "save", "tracker", "--message", "parent"],
            &env,
        )
        .await;
        assert_eq!(parent.code, conflict);
        assert!(parent.stderr.contains("error (save_parent_mismatch)"));
        assert!(
            parent.stderr.contains("agent-devbox app sync tracker"),
            "{}",
            parent.stderr
        );

        let sync = run(d, &mock.url, &["app", "sync", "tracker"], &env).await;
        assert_eq!(sync.code, 0, "{}", sync.stderr);
        assert!(sync
            .stdout
            .contains("tracker now shows saved draft fedcba9876 (12 files)"));
        assert!(ssh_log(d).contains(r#""op":"sync","force":false"#));

        // The stored session was replaced elsewhere: the server answers the renewal.
        mock.state.replaced.store(true, Ordering::SeqCst);
        let replaced = run(d, &mock.url, &["--json", "app", "save", "tracker"], &env).await;
        assert_eq!(replaced.code, conflict);
        let v = replaced.json();
        assert_eq!(v["error"]["details"]["reason"], "writer_session_replaced");
        assert!(v["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("agent-devbox app open tracker --take-over"));
    }

    #[tokio::test]
    async fn save_and_stop_go_through_one_workspace_session() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let env = [("AGENT_DEVBOX_SSH", ssh)];

        let save = run(
            dir.path(),
            &mock.url,
            &[
                "--json",
                "app",
                "save",
                "tracker",
                "--message",
                "Add owner column",
            ],
            &env,
        )
        .await;
        assert_eq!(save.code, 0, "{}", save.stderr);
        let v = save.json();
        assert_eq!(v["data"]["status"], "saved");
        let request_id = v["data"]["request_id"].as_str().unwrap().to_string();
        let log = ssh_log(dir.path());
        assert!(
            log.contains(&format!(
                r#""op":"save","request_id":"{request_id}","message":"Add owner column""#
            )),
            "{log}"
        );
        assert!(log.contains(&format!("session={SESSION_ID} url={}", mock.url)));

        let check = run(dir.path(), &mock.url, &["app", "check", "tracker"], &env).await;
        assert_eq!(check.code, 0, "{}", check.stderr);
        assert!(check.stdout.contains("[pass] typecheck"));

        let stop = run(
            dir.path(),
            &mock.url,
            &["--json", "app", "stop", "tracker"],
            &env,
        )
        .await;
        assert_eq!(stop.code, 0, "{}", stop.stderr);
        let v = stop.json();
        assert_eq!(v["data"]["unsaved_work"], false);
        let stops = mock.state.stop_requests.lock().unwrap().clone();
        assert_eq!(stops[0].tree_digest.as_deref(), Some("sha256:t1"));

        // Later commands renewed the stored session rather than taking a new one.
        let opens = mock.state.open_requests.lock().unwrap().clone();
        assert_eq!(opens[0].session_id, None);
        assert!(opens[1..]
            .iter()
            .all(|r| r.session_id.as_deref() == Some(SESSION_ID)));
    }

    #[tokio::test]
    async fn writer_session_active_maps_to_conflict_with_a_take_over_hint() {
        let mock = start_mock().await;
        mock.state.writer_active.store(true, Ordering::SeqCst);
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let out = run(
            dir.path(),
            &mock.url,
            &["--json", "app", "save", "tracker"],
            &[("AGENT_DEVBOX_SSH", ssh)],
        )
        .await;
        assert_eq!(out.code, ExitCode::ConflictOrQuota.as_i32());
        let v = out.json();
        assert_eq!(v["error"]["details"]["reason"], "writer_session_active");
        assert!(v["error"]["hint"].as_str().unwrap().contains("--take-over"));
        assert!(ssh_log(dir.path()).is_empty());
    }
}
