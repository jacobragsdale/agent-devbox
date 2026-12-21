//! `WorkspaceSession` against a fake SSH client (a bash script that speaks the tool protocol).
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_devbox_cli::session::{
    session_reasons, Cancel, Renewed, Renewer, SessionConfig, WorkspaceSession,
};
use agent_devbox_protocol::{reasons, ToolError, ToolOp, ToolResult};
use futures_util::future::BoxFuture;
use tempfile::TempDir;

use common::{fake_ssh, pid_alive, ssh_log, wait_gone, SESSION_ID};

struct FakeRenewer {
    calls: AtomicUsize,
    result: Mutex<Result<Renewed, ToolError>>,
}

impl FakeRenewer {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(Renewed {
                session_id: SESSION_ID.into(),
                host_alias: "adb-01j9x7k2ab".into(),
            })),
        })
    }

    fn failing(reason: &str) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Err(ToolError {
                reason: reason.into(),
                message: "another chat took over this app".into(),
                hint: None,
            })),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Renewer for FakeRenewer {
    fn renew(&self, current: String) -> BoxFuture<'static, Result<Renewed, ToolError>> {
        assert_eq!(
            current, SESSION_ID,
            "renewal must carry the current session"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        let result = self.result.lock().unwrap().clone();
        Box::pin(async move { result })
    }
}

fn config(dir: &Path) -> SessionConfig {
    let mut cfg = SessionConfig::new(
        fake_ssh(dir).into(),
        dir.join("ssh-config"),
        "adb-01j9x7k2ab".into(),
    );
    cfg.env
        .push(("AGENT_DEVBOX_URL".into(), "http://127.0.0.1:1".into()));
    cfg.timeouts.connect = Duration::from_secs(10);
    cfg.timeouts.request = Duration::from_millis(800);
    cfg.timeouts.close_grace = Duration::from_millis(500);
    cfg.idle_timeout = None;
    cfg
}

fn read(path: &str) -> ToolOp {
    ToolOp::Read {
        path: path.into(),
        offset: None,
        limit: None,
    }
}

fn file_path(result: &ToolResult) -> &str {
    match result {
        ToolResult::File { path, .. } => path,
        other => panic!("expected a file, got {other:?}"),
    }
}

fn file_content(result: &ToolResult) -> &str {
    match result {
        ToolResult::File { content, .. } => content,
        other => panic!("expected a file, got {other:?}"),
    }
}

fn starts(dir: &Path) -> usize {
    ssh_log(dir)
        .lines()
        .filter(|l| l.starts_with("start "))
        .count()
}

#[tokio::test]
async fn handshake_runs_first_and_the_session_reaches_the_child_environment() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::ok();
    let session = WorkspaceSession::new(config(dir.path()), SESSION_ID.into(), renewer.clone());

    let hello = session.connect().await.unwrap();
    assert_eq!(hello.base_commit, "c0ffee1");
    assert_eq!(hello.protocol, agent_devbox_protocol::TOOL_PROTOCOL_VERSION);
    assert!(session.local_port().is_some());

    let env = session.request(read("env.txt"), None).await.unwrap();
    assert_eq!(file_content(&env), SESSION_ID);

    let log = ssh_log(dir.path());
    let first_request = log.lines().find(|l| l.starts_with("req ")).unwrap();
    assert!(first_request.contains(r#""op":"hello""#), "{log}");
    assert!(log.contains(&format!("session={SESSION_ID} url=http://127.0.0.1:1")));
    assert_eq!(renewer.calls(), 0, "the first connection needs no renewal");
    session.close().await;
}

#[tokio::test]
async fn replies_are_matched_by_id_when_they_arrive_out_of_order() {
    let dir = TempDir::new().unwrap();
    let mut cfg = config(dir.path());
    cfg.timeouts.request = Duration::from_secs(10);
    let session = WorkspaceSession::new(cfg, SESSION_ID.into(), FakeRenewer::ok());
    session.connect().await.unwrap();

    let slow_done = Mutex::new(None);
    let fast_done = Mutex::new(None);
    let (slow, fast) = tokio::join!(
        async {
            let r = session.request(read("slow.txt"), None).await;
            *slow_done.lock().unwrap() = Some(Instant::now());
            r
        },
        async {
            // Sent after the slow read, answered before it.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let r = session.request(read("a.txt"), None).await;
            *fast_done.lock().unwrap() = Some(Instant::now());
            r
        }
    );
    let (slow, fast) = (slow.unwrap(), fast.unwrap());
    assert_eq!(file_path(&slow), "slow.txt");
    assert_eq!(file_content(&slow), "late");
    assert_eq!(file_path(&fast), "a.txt");
    assert!(fast_done.lock().unwrap().unwrap() < slow_done.lock().unwrap().unwrap());
    session.close().await;
}

#[tokio::test]
async fn a_timeout_does_not_poison_the_session() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::ok();
    let session = WorkspaceSession::new(config(dir.path()), SESSION_ID.into(), renewer.clone());
    session.connect().await.unwrap();
    let pid = session.child_pid().unwrap();

    let err = session.request(read("slow.txt"), None).await.unwrap_err();
    assert_eq!(err.reason, session_reasons::TIMEOUT);

    let ok = session.request(read("a.txt"), None).await.unwrap();
    assert_eq!(file_path(&ok), "a.txt");

    // The late reply to the timed-out read arrives now and must be dropped.
    tokio::time::sleep(Duration::from_millis(1600)).await;
    let ok = session.request(read("b.txt"), None).await.unwrap();
    assert_eq!(file_path(&ok), "b.txt");
    assert_eq!(
        session.child_pid(),
        Some(pid),
        "no reconnect after a timeout"
    );
    assert_eq!(renewer.calls(), 0);
    session.close().await;
}

#[tokio::test]
async fn a_mutating_request_is_never_resent_after_a_lost_reply() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::ok();
    let session = WorkspaceSession::new(config(dir.path()), SESSION_ID.into(), renewer.clone());
    session.connect().await.unwrap();

    let write = ToolOp::Write {
        path: "die.txt".into(),
        content: "x".into(),
        expected_revision: None,
    };
    let err = session.request(write, None).await.unwrap_err();
    assert_eq!(err.reason, session_reasons::OUTCOME_UNKNOWN);
    assert!(err.hint.unwrap().contains("before retrying"));

    // The next request reconnects (renewing first) and the write is still sent once.
    let ok = session.request(read("a.txt"), None).await.unwrap();
    assert_eq!(file_path(&ok), "a.txt");
    let writes = ssh_log(dir.path())
        .lines()
        .filter(|l| l.contains(r#""op":"write""#))
        .count();
    assert_eq!(writes, 1);
    assert_eq!(renewer.calls(), 1);
    assert_eq!(starts(dir.path()), 2);
    session.close().await;
}

#[tokio::test]
async fn a_read_is_resent_once_on_a_new_connection_after_a_broken_pipe() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::ok();
    let session = WorkspaceSession::new(config(dir.path()), SESSION_ID.into(), renewer.clone());
    session.connect().await.unwrap();
    let first = session.child_pid().unwrap();

    let result = session.request(read("die-once.txt"), None).await.unwrap();
    assert_eq!(file_content(&result), "second try");
    assert_eq!(renewer.calls(), 1, "renew before reconnecting");
    assert_eq!(starts(dir.path()), 2);
    assert_ne!(session.child_pid(), Some(first));
    assert!(wait_gone(first).await);
    session.close().await;
}

#[tokio::test]
async fn a_replaced_writer_session_is_surfaced_and_not_retried() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::failing(reasons::WRITER_SESSION_REPLACED);
    let session = WorkspaceSession::new(config(dir.path()), SESSION_ID.into(), renewer.clone());
    session.connect().await.unwrap();

    let err = session.request(read("die.txt"), None).await.unwrap_err();
    assert_eq!(err.reason, reasons::WRITER_SESSION_REPLACED);
    let err = session.request(read("a.txt"), None).await.unwrap_err();
    assert_eq!(err.reason, reasons::WRITER_SESSION_REPLACED);
    assert_eq!(renewer.calls(), 1, "no second renewal attempt");
    assert_eq!(starts(dir.path()), 1, "no new SSH child");
    session.close().await;
}

#[tokio::test]
async fn an_unknown_protocol_version_is_refused() {
    let dir = TempDir::new().unwrap();
    let mut cfg = config(dir.path());
    cfg.env.push(("FAKE_SSH_PROTOCOL".into(), "99".into()));
    let session = WorkspaceSession::new(cfg, SESSION_ID.into(), FakeRenewer::ok());
    let err = session.connect().await.unwrap_err();
    assert_eq!(err.reason, session_reasons::PROTOCOL_MISMATCH);
    assert!(err.message.contains("99"));
    assert!(!session.is_connected());
}

#[tokio::test]
async fn connection_errors_carry_redacted_ssh_stderr() {
    let dir = TempDir::new().unwrap();
    let mut cfg = config(dir.path());
    cfg.env.push(("FAKE_SSH_FAIL".into(), "1".into()));
    let session = WorkspaceSession::new(cfg, SESSION_ID.into(), FakeRenewer::ok());
    let err = session.connect().await.unwrap_err();
    assert_eq!(err.reason, session_reasons::CONNECTION_FAILED);
    assert!(err.message.contains("Permission denied"), "{}", err.message);
    assert!(!err.message.contains(SESSION_ID), "{}", err.message);
    assert!(err.message.contains("[REDACTED]"));
}

#[tokio::test]
async fn dropping_the_session_kills_the_child() {
    let dir = TempDir::new().unwrap();
    let session = WorkspaceSession::new(config(dir.path()), SESSION_ID.into(), FakeRenewer::ok());
    session.connect().await.unwrap();
    let pid = session.child_pid().unwrap();
    assert!(pid_alive(pid));
    drop(session);
    assert!(wait_gone(pid).await, "ssh child {pid} survived the drop");
}

#[tokio::test]
async fn close_ends_the_child_and_later_requests_fail() {
    let dir = TempDir::new().unwrap();
    let session = WorkspaceSession::new(config(dir.path()), SESSION_ID.into(), FakeRenewer::ok());
    session.connect().await.unwrap();
    let pid = session.child_pid().unwrap();
    session.close().await;
    assert!(wait_gone(pid).await);
    let err = session.request(read("a.txt"), None).await.unwrap_err();
    assert_eq!(err.reason, session_reasons::SESSION_CLOSED);
    assert_eq!(starts(dir.path()), 1);
}

#[tokio::test]
async fn an_idle_session_closes_and_reconnects_on_the_next_request() {
    let dir = TempDir::new().unwrap();
    let mut cfg = config(dir.path());
    cfg.idle_timeout = Some(Duration::from_millis(300));
    let renewer = FakeRenewer::ok();
    let session = WorkspaceSession::new(cfg, SESSION_ID.into(), renewer.clone());
    session.request(read("a.txt"), None).await.unwrap();
    let pid = session.child_pid().unwrap();
    let port = session.local_port().unwrap();

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!session.is_connected());
    assert!(wait_gone(pid).await, "idle ssh child {pid} still running");

    session.request(read("a.txt"), None).await.unwrap();
    assert_eq!(renewer.calls(), 1, "a reconnect after idle renews first");
    assert_ne!(session.child_pid(), Some(pid));
    assert_eq!(session.local_port(), Some(port), "preview URL kept");
    session.close().await;
}

#[tokio::test]
async fn cancelling_a_running_command_sends_cancel_with_its_id() {
    let dir = TempDir::new().unwrap();
    let mut cfg = config(dir.path());
    cfg.env.push(("FAKE_RUN_SECS".into(), "5".into()));
    let session = WorkspaceSession::new(cfg, SESSION_ID.into(), FakeRenewer::ok());
    session.connect().await.unwrap();

    let cancel = Cancel::new();
    let started = Instant::now();
    let run = ToolOp::Run {
        command: "npm test".into(),
        cwd: None,
        timeout_secs: Some(30),
    };
    let (result, ()) = tokio::join!(session.request(run, Some(&cancel)), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let err = result.unwrap_err();
    assert_eq!(err.reason, "cancelled");
    assert!(started.elapsed() < Duration::from_secs(3));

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
    assert!(
        run_line.contains(r#""timeout_secs":30"#),
        "the run's own timeout is sent"
    );
    session.close().await;
}
