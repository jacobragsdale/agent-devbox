//! The MCP server loop driven in-process over in-memory pipes, against the mock API and
//! (on Unix) the fake SSH client.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use agent_devbox_cli::client::ApiClient;
use agent_devbox_cli::config::AuthMode;
use agent_devbox_cli::mcp::{serve, tool_specs, Adapter, ChatKey, McpConfig};
use agent_devbox_protocol::limits::MAX_TOOL_TEXT_BYTES;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio::task::JoinHandle;

use common::{start_mock, Mock};

struct Client {
    writer: Option<WriteHalf<DuplexStream>>,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    next_id: u64,
}

impl Client {
    async fn send(&mut self, msg: Value) {
        let mut line = serde_json::to_vec(&msg).unwrap();
        line.push(b'\n');
        let w = self.writer.as_mut().unwrap();
        w.write_all(&line).await.unwrap();
        w.flush().await.unwrap();
    }

    async fn send_raw(&mut self, raw: &str) {
        let w = self.writer.as_mut().unwrap();
        w.write_all(raw.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
    }

    async fn next_message(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(20), self.lines.next_line())
            .await
            .expect("no message from the server")
            .unwrap()
            .expect("server closed stdout");
        assert!(!line.contains('\n'));
        serde_json::from_str(&line).unwrap()
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        let msg = self.next_message().await;
        assert_eq!(msg["id"], id, "unexpected message {msg}");
        msg
    }

    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let msg = self
            .request("tools/call", json!({ "name": tool, "arguments": args }))
            .await;
        msg["result"].clone()
    }

    /// A call from one OpenCode chat, named the way OpenCode names it in `_meta`.
    async fn call_in(&mut self, chat: &str, tool: &str, args: Value) -> Value {
        let msg = self
            .request(
                "tools/call",
                json!({
                    "name": tool,
                    "arguments": args,
                    "_meta": { "ai.opencode/sessionID": chat },
                }),
            )
            .await;
        msg["result"].clone()
    }
}

fn opencode_chat(id: &str) -> ChatKey {
    ChatKey::from_meta(Some(&json!({ "ai.opencode/sessionID": id }))).unwrap()
}

fn text(result: &Value) -> String {
    result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "text")
        .map(|c| c["text"].as_str().unwrap().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_text(result: &Value) -> Value {
    serde_json::from_str(&text(result)).unwrap_or_else(|e| panic!("{e}: {}", text(result)))
}

fn start(dir: &Path, mock: &Mock, ssh: PathBuf) -> (Client, JoinHandle<()>, Arc<Adapter>) {
    agent_devbox_cli::init_tls_provider();
    let api = ApiClient::new(
        &mock.url,
        10,
        AuthMode::DevHeader {
            user: "alice@contoso.com".into(),
            groups: None,
        },
    )
    .unwrap();
    let cfg = McpConfig {
        state_dir: dir.join("state"),
        exe_path: PathBuf::from("/usr/local/bin/agent-devbox"),
        ssh_program: ssh.into_os_string(),
        idle_timeout: None,
        workspace_wait: Duration::from_secs(10),
        shutdown_grace: Duration::from_secs(1),
    };
    let adapter = Arc::new(Adapter::new(api, cfg));
    let (client_end, server_end) = tokio::io::duplex(4 << 20);
    let (server_read, server_write) = tokio::io::split(server_end);
    let handle = tokio::spawn(serve(
        server_read,
        server_write,
        adapter.clone(),
        std::future::pending(),
    ));
    let (client_read, client_write) = tokio::io::split(client_end);
    let client = Client {
        writer: Some(client_write),
        lines: BufReader::new(client_read).lines(),
        next_id: 0,
    };
    (client, handle, adapter)
}

const ALL_TOOLS: &[&str] = &[
    "env_list",
    "env_check",
    "app_list",
    "app_create",
    "app_status",
    "app_open",
    "app_history",
    "app_restore",
    "deploy_dev",
    "deploy_status",
    "release_history",
    "release_request",
    "release_rollback",
    "access_list",
    "access_check",
    "access_grant",
    "access_revoke",
    "confirmation_status",
    "read_file",
    "write_file",
    "edit_file",
    "delete_file",
    "list_files",
    "search_files",
    "run_command",
    "preview",
    "screenshot",
    "check",
    "save",
    "sync",
    "workspace_status",
    "app_stop",
];

#[tokio::test]
async fn initialize_negotiates_and_tools_list_has_every_tool() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let (mut c, _server, _adapter) = start(dir.path(), &mock, "/nonexistent/ssh".into());

    let init = c
        .request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert_eq!(init["result"]["serverInfo"]["name"], "agent-devbox");

    let other = c
        .request("initialize", json!({ "protocolVersion": "2024-11-05" }))
        .await;
    assert_eq!(other["result"]["protocolVersion"], "2024-11-05");
    let unknown = c
        .request("initialize", json!({ "protocolVersion": "1999-01-01" }))
        .await;
    assert_eq!(
        unknown["result"]["protocolVersion"],
        agent_devbox_cli::mcp::SUPPORTED_PROTOCOL_VERSIONS[0]
    );

    // Notifications get no answer: the next message is the ping's.
    c.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let ping = c.request("ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));

    let list = c.request("tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), ALL_TOOLS.len());
    for name in ALL_TOOLS {
        assert!(names.contains(name), "missing tool {name}");
    }
    for spec in tool_specs().iter().filter(|s| s.workspace) {
        let tool = tools.iter().find(|t| t["name"] == spec.name).unwrap();
        let required = tool["inputSchema"]["required"].as_array().unwrap();
        assert!(
            required.contains(&json!("app")),
            "{} must require app",
            spec.name
        );
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(!tool["description"].as_str().unwrap().is_empty());
    }

    let missing = c.request("resources/list", json!({})).await;
    assert_eq!(missing["error"]["code"], -32601);
    let bad_tool = c
        .request(
            "tools/call",
            json!({ "name": "format_disk", "arguments": {} }),
        )
        .await;
    assert_eq!(bad_tool["error"]["code"], -32602);

    c.send_raw("{not json\n").await;
    let parse = c.next_message().await;
    assert_eq!(parse["error"]["code"], -32700);
    assert_eq!(parse["id"], Value::Null);
}

#[tokio::test]
async fn release_and_grant_return_a_browser_confirmation_never_a_change() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let (mut c, _server, _adapter) = start(dir.path(), &mock, "/nonexistent/ssh".into());

    let r = c
        .call("release_request", json!({ "app": "tracker", "number": 3 }))
        .await;
    assert_eq!(r["isError"], false);
    let t = text(&r);
    assert!(t.contains("https://devbox.example.com/portal/confirm/cf-release-1"));
    assert!(t.contains("cannot confirm"));
    assert!(t.contains("approver"));

    let g = c
        .call(
            "access_grant",
            json!({ "app": "tracker", "principals": ["bob@contoso.com"], "review": 3 }),
        )
        .await;
    assert_eq!(g["isError"], false);
    let v = json_text(&g);
    assert_eq!(v["pending"]["confirmation"]["id"], "cf-grant-1");
    assert_eq!(v["request_id"].as_str().unwrap().len(), 32);
    let req = mock.state.access_requests.lock().unwrap()[0].clone();
    assert_eq!(req.add, vec!["bob@contoso.com".to_string()]);
    assert_eq!(
        req.scope,
        agent_devbox_protocol::AccessScope::Review { release: 3 }
    );

    let failed = c
        .call("release_request", json!({ "app": "tracker", "number": 99 }))
        .await;
    assert_eq!(failed["isError"], true);
    assert!(text(&failed).contains("build_not_ready"));

    let invalid = c.call("app_status", json!({ "app": "../admin" })).await;
    assert_eq!(invalid["isError"], true);

    // A display name shared by two grants: the candidates reach the model.
    let ambiguous = c
        .call(
            "access_revoke",
            json!({ "app": "tracker", "principals": ["Bob"] }),
        )
        .await;
    assert_eq!(ambiguous["isError"], true);
    let t = text(&ambiguous);
    assert!(t.contains("ambiguous_name"), "{t}");
    assert!(
        t.contains("Bob (user, directory ID 22222222-2222-2222-2222-222222222222)"),
        "{t}"
    );
    assert!(
        t.contains("Bob (group, directory ID 44444444-4444-4444-4444-444444444444)"),
        "{t}"
    );
    assert!(t.contains("email address"), "{t}");
}

#[tokio::test]
async fn env_tools_cover_choosing_an_environment_without_a_shell() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let (mut c, _server, _adapter) = start(dir.path(), &mock, "/nonexistent/ssh".into());

    let all = json_text(&c.call("env_list", json!({})).await);
    assert_eq!(all["count"], 2);
    assert_eq!(all["envs"][0]["id"], "fi/web-apps");
    assert_eq!(all["envs"][0]["data_tier"], "api");
    assert!(all["next"].as_str().unwrap().contains("env_check"));
    let some = json_text(&c.call("env_list", json!({ "query": "RISK" })).await);
    assert_eq!(some["count"], 1);
    assert_eq!(some["envs"][0]["id"], "risk/data-api");
    let none = json_text(&c.call("env_list", json!({ "query": "zzz" })).await);
    assert_eq!(none["count"], 0);

    let allowed = c.call("env_check", json!({ "env": "fi/web-apps" })).await;
    assert_eq!(allowed["isError"], false);
    let v = json_text(&allowed);
    assert_eq!(v["allowed"], true);
    assert!(v["next"].as_str().unwrap().contains("app_create"));
    let denied = json_text(&c.call("env_check", json!({ "env": "risk/data-api" })).await);
    assert_eq!(denied["allowed"], false);
    assert_eq!(denied["missing_groups"][0]["name"], "adb-risk-data-api");
    assert_eq!(denied["request_url"], "https://access.example.com/request");
    let invalid = c.call("env_check", json!({ "env": "../etc" })).await;
    assert_eq!(invalid["isError"], true);

    // Hundreds of environments still answer within the bound, as valid JSON.
    mock.state.extra_envs.store(400, Ordering::SeqCst);
    let many = c.call("env_list", json!({})).await;
    let t = text(&many);
    assert!(t.len() <= MAX_TOOL_TEXT_BYTES, "{} bytes", t.len());
    let v: Value = serde_json::from_str(&t).unwrap();
    assert_eq!(v["count"], 402);
    let listed = v["envs"].as_array().unwrap().len() as u64;
    let missing = v["envs_not_listed"].as_u64().unwrap_or(0);
    assert_eq!(listed + missing, 402);
    assert!(v["envs_note"].is_string());
}

#[tokio::test]
async fn release_history_and_restore_pending() {
    let mock = start_mock().await;
    let dir = TempDir::new().unwrap();
    let (mut c, _server, _adapter) = start(dir.path(), &mock, "/nonexistent/ssh".into());

    let history = json_text(&c.call("release_history", json!({ "app": "tracker" })).await);
    assert_eq!(history["count"], 2);
    assert_eq!(history["releases"][0]["number"], 3, "newest first");
    assert_eq!(
        history["releases"][0]["review"]["url"],
        "https://r3-tracker.review.example.com/"
    );

    let pending = c.call("app_status", json!({ "app": "restoring" })).await;
    assert_eq!(pending["isError"], true);
    let t = text(&pending);
    assert!(t.contains("restore_pending"), "{t}");
    assert!(
        t.contains("agent-devbox admin reconcile --after-restore"),
        "{t}"
    );
}

#[test]
fn chat_keys_come_from_meta_and_stay_opaque() {
    let key = |meta: Value| ChatKey::from_meta(Some(&meta));
    assert_eq!(ChatKey::from_meta(None).unwrap(), ChatKey::Default);
    assert_eq!(key(json!({})).unwrap(), ChatKey::Default);
    assert_eq!(key(json!("not an object")).unwrap(), ChatKey::Default);
    assert_eq!(
        key(json!({ "ai.opencode/sessionID": "" })).unwrap(),
        ChatKey::Default
    );
    assert_eq!(
        key(json!({ "ai.opencode/sessionID": 7 })).unwrap(),
        ChatKey::Default
    );

    let a = opencode_chat("ses_a");
    assert_eq!(a, opencode_chat("ses_a"));
    assert_ne!(a, opencode_chat("ses_b"));
    assert_ne!(a, ChatKey::Default);
    // A client cannot name the default chat.
    assert_ne!(opencode_chat("default"), ChatKey::Default);
    // OpenCode's key wins; the generic keys are used when it is missing or empty.
    assert_eq!(
        key(json!({ "ai.opencode/sessionID": "ses_a", "sessionId": "other" })).unwrap(),
        a
    );
    assert_eq!(
        key(json!({ "ai.opencode/sessionID": "", "sessionId": "ses_a" })).unwrap(),
        a
    );
    assert_eq!(key(json!({ "session_id": "ses_a" })).unwrap(), a);

    let secret = "ses_secret_value";
    assert!(!format!("{:?}", opencode_chat(secret)).contains(secret));
    let err = key(json!({ "sessionId": "x".repeat(513) })).unwrap_err();
    assert_eq!(err.reason, "invalid_input");
}

#[cfg(unix)]
mod with_fake_ssh {
    use super::*;
    use common::{
        fake_ssh, fake_ssh_with, pid_alive, ssh_log, wait_gone, APP_ID, SESSION_ID,
        TAKE_OVER_SESSION_ID,
    };

    fn starts(dir: &Path) -> usize {
        ssh_log(dir)
            .lines()
            .filter(|l| l.starts_with("start "))
            .count()
    }

    fn reason(result: &Value) -> String {
        assert_eq!(result["isError"], true, "{}", text(result));
        text(result)
    }

    #[tokio::test]
    async fn writer_session_ids_never_reach_the_model() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, _server, _adapter) = start(dir.path(), &mock, ssh);

        let open = c.call("app_open", json!({ "app": "tracker" })).await;
        let v = json_text(&open);
        assert_eq!(v["writer_session"]["holder_upn"], "alice@contoso.com");
        assert!(v["writer_session"]["expires_at"].is_string());
        assert!(v["writer_session"].get("id").is_none());
        assert!(!text(&open).contains(SESSION_ID));

        // The fake helper echoes the session from its environment into this file.
        let leak = c
            .call("read_file", json!({ "app": "tracker", "path": "env.txt" }))
            .await;
        assert!(!text(&leak).contains(SESSION_ID), "{}", text(&leak));
        assert!(text(&leak).contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn save_names_refused_files_and_explains_conflicts() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, _server, _adapter) = start(dir.path(), &mock, ssh);
        c.call("app_open", json!({ "app": "tracker" })).await;

        let two = c
            .call("save", json!({ "app": "tracker", "message": "reject-two" }))
            .await;
        assert_eq!(two["isError"], false, "{}", text(&two));
        let v = json_text(&two);
        assert_eq!(v["status"], "saved_partial");
        assert_eq!(v["rejected_count"], 2);
        assert_eq!(v["rejected"][0]["path"], ".env");
        assert_eq!(v["rejected"][0]["reason"], "secret_detected");
        assert_eq!(v["rejected"][0]["line"], 3);
        assert_eq!(v["rejected"][1]["detail"], "2 MB is over the 512 KB limit");
        assert!(v["next"].as_str().unwrap().contains("refused"));
        assert!(v["request_id"].is_string());

        let many = c
            .call(
                "save",
                json!({ "app": "tracker", "message": "reject-many" }),
            )
            .await;
        let t = text(&many);
        assert!(t.len() <= MAX_TOOL_TEXT_BYTES, "{} bytes", t.len());
        let v: Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["rejected_count"], 600);
        let listed = v["rejected"].as_array().unwrap();
        assert!(listed.len() > 100, "only {} listed", listed.len());
        assert!(listed
            .iter()
            .all(|r| r["path"].is_string() && r["reason"].is_string()));
        assert_eq!(
            listed.len() as u64 + v["rejected_not_listed"].as_u64().unwrap(),
            600
        );
        let by_reason = v["rejected_by_reason"].as_object().unwrap();
        assert_eq!(by_reason["secret_detected"], 200);
        assert_eq!(by_reason["file_too_large"], 400);

        let frozen = c
            .call("save", json!({ "app": "tracker", "message": "frozen" }))
            .await;
        assert_eq!(frozen["isError"], true);
        assert!(text(&frozen).contains("dependencies_frozen"));
        assert!(text(&frozen).contains("lockfiles cannot change"));
        let parent = c
            .call("save", json!({ "app": "tracker", "message": "parent" }))
            .await;
        assert!(text(&parent).contains("save_parent_mismatch"));
        assert!(text(&parent).contains("call sync"));
    }

    #[tokio::test]
    async fn a_save_with_nothing_to_save_syncs_and_status_shows_behind() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, _server, _adapter) = start(dir.path(), &mock, ssh);
        c.call("app_open", json!({ "app": "tracker" })).await;

        std::fs::write(dir.path().join("behind"), "").unwrap();
        let behind = c
            .call("workspace_status", json!({ "app": "tracker" }))
            .await;
        assert_eq!(behind["isError"], false, "{}", text(&behind));
        let v = json_text(&behind);
        assert_eq!(v["behind"], true);
        assert_eq!(v["draft_commit"], "fedcba9876");
        assert!(v["next"].as_str().unwrap().contains("Call sync"));
        std::fs::write(dir.path().join("dirty"), "").unwrap();
        let both = json_text(
            &c.call("workspace_status", json!({ "app": "tracker" }))
                .await,
        );
        assert!(both["next"]
            .as_str()
            .unwrap()
            .contains("Ask the person which to keep"));
        std::fs::remove_file(dir.path().join("behind")).unwrap();
        std::fs::remove_file(dir.path().join("dirty")).unwrap();
        let clean = json_text(
            &c.call("workspace_status", json!({ "app": "tracker" }))
                .await,
        );
        assert_eq!(clean["behind"], false);
        assert!(clean.get("draft_commit").is_none());

        let nothing = c
            .call("save", json!({ "app": "tracker", "message": "nothing" }))
            .await;
        assert_eq!(nothing["isError"], false, "{}", text(&nothing));
        let v = json_text(&nothing);
        assert_eq!(v["status"], "synced");
        assert_eq!(v["commit"], "fedcba9876");
        assert!(v["next"].as_str().unwrap().starts_with("Nothing to save"));

        let overflow = c
            .call(
                "save",
                json!({ "app": "tracker", "message": "reject-overflow" }),
            )
            .await;
        let v = json_text(&overflow);
        assert_eq!(v["rejected_count"], 1402);
        assert_eq!(v["rejected_unlisted_by_workspace"], 1400);
        let listed = v["rejected"].as_array().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|r| r["reason"] != "not_listed"));

        let stop = c
            .call(
                "app_stop",
                json!({ "app": "tracker", "message": "nothing" }),
            )
            .await;
        assert_eq!(stop["isError"], false, "{}", text(&stop));
        let v = json_text(&stop);
        assert_eq!(v["saved"]["status"], "synced");
        assert_eq!(v["unsaved_work"], false);
        assert!(v["save_error"].is_null());
        let stops = mock.state.stop_requests.lock().unwrap().clone();
        assert_eq!(stops[0].tree_digest.as_deref(), Some("sha256:t1"));
    }

    #[tokio::test]
    async fn chats_sharing_one_process_never_share_an_open_app() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, _server, adapter) = start(dir.path(), &mock, ssh);
        let (chat_a, chat_b) = ("ses_chat_a", "ses_chat_b");

        let open_a = c
            .call_in(chat_a, "app_open", json!({ "app": "tracker" }))
            .await;
        assert_eq!(open_a["isError"], false, "{}", text(&open_a));
        let pid_a = adapter
            .session_pid_in(&opencode_chat(chat_a), "tracker")
            .await
            .unwrap();
        assert_eq!(starts(dir.path()), 1);

        // Neither another chat nor a caller without `_meta` inherits A's open app.
        let read_b = c
            .call_in(
                chat_b,
                "read_file",
                json!({ "app": "tracker", "path": "a.txt" }),
            )
            .await;
        assert!(reason(&read_b).contains("app_not_open"));
        let write_default = c
            .call(
                "write_file",
                json!({ "app": "tracker", "path": "a.txt", "content": "x" }),
            )
            .await;
        assert!(reason(&write_default).contains("app_not_open"));
        let stop_b = c
            .call_in(chat_b, "app_stop", json!({ "app": "tracker" }))
            .await;
        assert!(reason(&stop_b).contains("app_not_open"));
        assert!(mock.state.stop_requests.lock().unwrap().is_empty());
        assert_eq!(starts(dir.path()), 1, "no SSH child for chat B");
        assert!(pid_alive(pid_a));

        // B's open goes to the server without A's session, so the server refuses it.
        mock.state.writer_active.store(true, Ordering::SeqCst);
        let open_b = c
            .call_in(chat_b, "app_open", json!({ "app": "tracker" }))
            .await;
        assert!(reason(&open_b).contains("writer_session_active"));
        let last = mock
            .state
            .open_requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap();
        assert_eq!(last.session_id, None);
        assert!(!last.take_over);
        assert_eq!(starts(dir.path()), 1);
        assert!(pid_alive(pid_a));

        // B takes over: A's SSH child is closed and A's session forgotten.
        mock.state.take_over_session.store(true, Ordering::SeqCst);
        let take = c
            .call_in(
                chat_b,
                "app_open",
                json!({ "app": "tracker", "take_over": true }),
            )
            .await;
        assert_eq!(take["isError"], false, "{}", text(&take));
        let last = mock
            .state
            .open_requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap();
        assert_eq!(last.session_id, None);
        assert!(last.take_over);
        assert!(
            wait_gone(pid_a).await,
            "chat A's ssh child {pid_a} survived"
        );
        let pid_b = adapter
            .session_pid_in(&opencode_chat(chat_b), "tracker")
            .await
            .unwrap();
        assert_ne!(pid_b, pid_a);
        assert!(ssh_log(dir.path()).contains(&format!("session={TAKE_OVER_SESSION_ID} ")));
        assert_eq!(
            adapter
                .session_pid_in(&opencode_chat(chat_a), "tracker")
                .await,
            None
        );

        // A's next write fails plainly and does not reconnect.
        let write_a = c
            .call_in(
                chat_a,
                "write_file",
                json!({ "app": "tracker", "path": "a.txt", "content": "x" }),
            )
            .await;
        assert!(reason(&write_a).contains("writer_session_replaced"));
        assert_eq!(starts(dir.path()), 2, "only B's child started since");
        assert!(!ssh_log(dir.path()).contains(r#""op":"write""#));

        let read_b = c
            .call_in(
                chat_b,
                "read_file",
                json!({ "app": "tracker", "path": "b.txt" }),
            )
            .await;
        assert_eq!(read_b["isError"], false, "{}", text(&read_b));

        // A reopening without take_over asks the server afresh and is refused.
        let reopen_a = c
            .call_in(chat_a, "app_open", json!({ "app": "tracker" }))
            .await;
        assert!(reason(&reopen_a).contains("writer_session_active"));
        let last = mock
            .state
            .open_requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap();
        assert_eq!(last.session_id, None);

        // B renews its own session, never A's.
        mock.state.writer_active.store(false, Ordering::SeqCst);
        let renew_b = c
            .call_in(chat_b, "app_open", json!({ "app": "tracker" }))
            .await;
        assert_eq!(renew_b["isError"], false, "{}", text(&renew_b));
        let last = mock
            .state
            .open_requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap();
        assert_eq!(last.session_id.as_deref(), Some(TAKE_OVER_SESSION_ID));
    }

    #[tokio::test]
    async fn a_workspace_tool_for_an_unopened_app_fails_and_starts_nothing() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, _server, _adapter) = start(dir.path(), &mock, ssh);

        // Known to the adapter through app_status, but still not opened.
        let status = c.call("app_status", json!({ "app": "tracker" })).await;
        assert_eq!(status["isError"], false);

        for (tool, args) in [
            ("read_file", json!({ "app": "tracker", "path": "a.txt" })),
            ("run_command", json!({ "app": APP_ID, "command": "ls" })),
            ("save", json!({ "app": "other-app" })),
        ] {
            let r = c.call(tool, args).await;
            assert_eq!(r["isError"], true, "{tool}");
            assert!(text(&r).contains("app_open"), "{}", text(&r));
        }
        assert!(ssh_log(dir.path()).is_empty(), "no SSH child may start");
        assert!(mock.state.open_requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn open_then_read_edit_preview_screenshot_and_bounded_text() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, _server, _adapter) = start(dir.path(), &mock, ssh);

        let open = c.call("app_open", json!({ "app": "tracker" })).await;
        assert_eq!(open["isError"], false, "{}", text(&open));
        let v = json_text(&open);
        assert_eq!(v["base_commit"], "c0ffee1");
        assert!(
            !text(&open).contains(SESSION_ID),
            "session ID stays private"
        );
        assert_eq!(
            mock.state.cert_session_headers.lock().unwrap().as_slice(),
            &[Some(SESSION_ID.to_string())]
        );
        assert!(ssh_log(dir.path()).contains(&format!("session={SESSION_ID} url={}", mock.url)));

        let read = c
            .call(
                "read_file",
                json!({ "app": "tracker", "path": "src/App.tsx" }),
            )
            .await;
        let v = json_text(&read);
        assert_eq!(v["revision"], "sha256:r1");
        assert_eq!(v["content"], "hello from src/App.tsx");

        // The app ID resolves to the same open app.
        let by_id = c
            .call("read_file", json!({ "app": APP_ID, "path": "b.txt" }))
            .await;
        assert_eq!(by_id["isError"], false);

        let edit = c
            .call(
                "edit_file",
                json!({
                    "app": "tracker",
                    "path": "src/App.tsx",
                    "expected_revision": "sha256:r1",
                    "edits": [{ "old": "hello", "new": "hi" }],
                }),
            )
            .await;
        let v = json_text(&edit);
        assert_eq!(v["revision"], "sha256:r2");
        assert_eq!(v["replacements"], 1);
        assert!(ssh_log(dir.path())
            .contains(r#""edits":[{"old":"hello","new":"hi","replace_all":false}]"#));

        let stale = c
            .call(
                "edit_file",
                json!({
                    "app": "tracker",
                    "path": "src/App.tsx",
                    "expected_revision": "sha256:old",
                    "edits": [{ "old": "a", "new": "b" }],
                }),
            )
            .await;
        assert_eq!(stale["isError"], true);
        assert!(text(&stale).contains("revision_mismatch"));

        let outside = c
            .call(
                "read_file",
                json!({ "app": "tracker", "path": "../etc/passwd" }),
            )
            .await;
        assert_eq!(outside["isError"], true);
        assert!(text(&outside).contains("path_outside_project"));

        let preview = c
            .call("preview", json!({ "app": "tracker", "action": "start" }))
            .await;
        let v = json_text(&preview);
        assert!(v["url"].as_str().unwrap().starts_with("http://127.0.0.1:"));

        let shot = c.call("screenshot", json!({ "app": "tracker" })).await;
        assert_eq!(shot["isError"], false);
        let content = shot["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/png");
        assert_eq!(content[0]["data"], "iVBORw0KGgo=");
        assert!(text(&shot).contains("GET /api/items 500"));

        let big = c
            .call("read_file", json!({ "app": "tracker", "path": "big.txt" }))
            .await;
        let t = text(&big);
        assert!(t.len() <= MAX_TOOL_TEXT_BYTES, "{} bytes", t.len());
        let v: Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["truncated"], true);
    }

    #[tokio::test]
    async fn cancelled_notification_sends_cancel_for_an_in_flight_run() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh_with(dir.path(), &[("FAKE_RUN_SECS", "5")]);
        let (mut c, _server, _adapter) = start(dir.path(), &mock, ssh);
        let open = c.call("app_open", json!({ "app": "tracker" })).await;
        assert_eq!(open["isError"], false, "{}", text(&open));

        c.send(json!({
            "jsonrpc": "2.0", "id": "run-1", "method": "tools/call",
            "params": { "name": "run_command", "arguments": { "app": "tracker", "command": "npm test" } },
        }))
        .await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        c.send(json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": "run-1", "reason": "user stopped it" },
        }))
        .await;
        tokio::time::sleep(Duration::from_millis(400)).await;

        let log = ssh_log(dir.path());
        let run_line = log.lines().find(|l| l.contains(r#""op":"run""#)).unwrap();
        let run_id: String = run_line
            .split(r#""id":"#)
            .nth(1)
            .unwrap()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        assert!(
            log.contains(&format!(r#""op":"cancel","target":{run_id}"#)),
            "{log}"
        );

        // No answer for the cancelled request: the next message is the ping's.
        let ping = c.request("ping", json!({})).await;
        assert_eq!(ping["result"], json!({}));
    }

    #[tokio::test]
    async fn writer_session_active_is_a_tool_error_until_take_over() {
        let mock = start_mock().await;
        mock.state.writer_active.store(true, Ordering::SeqCst);
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, _server, _adapter) = start(dir.path(), &mock, ssh);

        let refused = c.call("app_open", json!({ "app": "tracker" })).await;
        assert_eq!(refused["isError"], true);
        assert!(text(&refused).contains("writer_session_active"));
        assert!(text(&refused).contains("take_over"));
        assert!(ssh_log(dir.path()).is_empty());

        let taken = c
            .call("app_open", json!({ "app": "tracker", "take_over": true }))
            .await;
        assert_eq!(taken["isError"], false, "{}", text(&taken));
        let reqs = mock.state.open_requests.lock().unwrap().clone();
        assert!(reqs.last().unwrap().take_over);

        // A second app_open renews with the session this chat holds.
        let again = c.call("app_open", json!({ "app": "tracker" })).await;
        assert_eq!(again["isError"], false);
        let reqs = mock.state.open_requests.lock().unwrap().clone();
        assert_eq!(reqs.last().unwrap().session_id.as_deref(), Some(SESSION_ID));
    }

    #[tokio::test]
    async fn app_stop_saves_stops_with_the_tree_digest_and_forgets_the_app() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, _server, adapter) = start(dir.path(), &mock, ssh);
        c.call("app_open", json!({ "app": "tracker" })).await;
        let pid = adapter.session_pid("tracker").await.unwrap();

        let stop = c.call("app_stop", json!({ "app": "tracker" })).await;
        assert_eq!(stop["isError"], false, "{}", text(&stop));
        let v = json_text(&stop);
        assert_eq!(v["unsaved_work"], false);
        assert_eq!(v["saved"]["commit"], "abc1234def");
        let stops = mock.state.stop_requests.lock().unwrap().clone();
        assert_eq!(stops[0].tree_digest.as_deref(), Some("sha256:t1"));
        assert!(wait_gone(pid).await);

        let after = c
            .call("read_file", json!({ "app": "tracker", "path": "a.txt" }))
            .await;
        assert_eq!(after["isError"], true);
    }

    #[tokio::test]
    async fn stdin_eof_closes_every_session() {
        let mock = start_mock().await;
        let dir = TempDir::new().unwrap();
        let ssh = fake_ssh(dir.path());
        let (mut c, server, adapter) = start(dir.path(), &mock, ssh);
        let open = c.call("app_open", json!({ "app": "tracker" })).await;
        assert_eq!(open["isError"], false, "{}", text(&open));
        let pid = adapter.session_pid("tracker").await.unwrap();

        // Dropping one half of a split duplex keeps the stream open; shut down the write side.
        let mut writer = c.writer.take().unwrap();
        writer.shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("server did not stop on EOF")
            .unwrap();
        assert!(wait_gone(pid).await, "ssh child {pid} outlived the server");
        assert_eq!(adapter.session_pid("tracker").await, None);
    }
}
