//! `WorkspaceSession` over pipes to the real workspace helper.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_devbox_cli::session::{
    session_reasons, Renewed, Renewer, SessionConfig, WorkspaceSession,
};
use agent_devbox_protocol::{reasons, ToolError, ToolOp, ToolResult};
use futures_util::future::BoxFuture;
use tempfile::TempDir;

use common::{
    canned_ssh, helper_ssh, kill, pid_alive, pid_from, script, start_mock, starts, wait_gone,
    SESSION_ID,
};

struct FakeRenewer {
    calls: AtomicUsize,
    delay: Duration,
    result: Mutex<Result<Renewed, ToolError>>,
}

impl FakeRenewer {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
            result: Mutex::new(Ok(Renewed {
                session_id: SESSION_ID.into(),
                host_alias: "adb-01j9x7k2ab".into(),
            })),
        })
    }

    fn failing(reason: &str) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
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
        let delay = self.delay;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            result
        })
    }
}

fn config(dir: &Path, ssh: PathBuf) -> SessionConfig {
    let mut cfg = SessionConfig::new(ssh.into(), dir.join("ssh-config"), "adb-01j9x7k2ab".into());
    cfg.timeouts.connect = Duration::from_secs(10);
    cfg.timeouts.request = Duration::from_millis(1500);
    cfg.timeouts.close_grace = Duration::from_millis(500);
    cfg.idle_timeout = None;
    cfg
}

/// A connected session to the real helper, with the config changed by `adjust`.
async fn connected(
    dir: &Path,
    renewer: Arc<FakeRenewer>,
    adjust: impl FnOnce(&mut SessionConfig),
) -> (WorkspaceSession, common::Mock) {
    let mock = start_mock().await;
    let mut cfg = config(dir, helper_ssh(dir, &mock));
    adjust(&mut cfg);
    let session = WorkspaceSession::new(cfg, SESSION_ID.into(), renewer);
    let hello = session.connect().await.unwrap();
    assert_eq!(hello.protocol, agent_devbox_protocol::TOOL_PROTOCOL_VERSION);
    (session, mock)
}

fn read(path: &str) -> ToolOp {
    ToolOp::Read {
        path: path.into(),
        offset: None,
        limit: None,
    }
}

fn run(command: &str) -> ToolOp {
    ToolOp::Run {
        command: command.into(),
        cwd: None,
        timeout_secs: None,
    }
}

async fn reads_the_readme(session: &WorkspaceSession) {
    match session.request(read("README.md"), None).await {
        Ok(ToolResult::File { content, .. }) => assert_eq!(content, "hello\n"),
        other => panic!("expected a file, got {other:?}"),
    }
}

#[tokio::test]
async fn replies_are_matched_by_id_when_they_arrive_out_of_order() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::ok();
    let (session, _mock) = connected(dir.path(), renewer.clone(), |_| ()).await;
    assert_eq!(renewer.calls(), 0, "the first connection needs no renewal");

    let slow = async {
        let result = session.request(run("sleep 1; echo late"), None).await;
        (result.unwrap(), Instant::now())
    };
    let fast = async {
        // Sent after the slow command, answered before it.
        tokio::time::sleep(Duration::from_millis(100)).await;
        reads_the_readme(&session).await;
        Instant::now()
    };
    let ((slow, slow_done), fast_done) = tokio::join!(slow, fast);
    assert!(matches!(slow, ToolResult::Ran { stdout, .. } if stdout == "late\n"));
    assert!(fast_done < slow_done);
    session.close().await;
}

#[tokio::test]
async fn a_check_that_times_out_is_stopped_and_the_session_stays_usable() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::ok();
    let (session, _mock) = connected(dir.path(), renewer.clone(), |cfg| {
        cfg.timeouts.check = Duration::from_millis(1500);
    })
    .await;
    let ssh = session.child_pid();
    std::fs::write(
        dir.path().join("repo/devbox.toml"),
        "[[check]]\nname = \"slow\"\ncommand = \"echo $$ > ../check.pid; exec sleep 60\"\n",
    )
    .unwrap();

    let err = session.request(ToolOp::Check, None).await.unwrap_err();
    assert_eq!(err.reason, session_reasons::TIMEOUT);
    let pid = pid_from(&dir.path().join("check.pid")).await;
    assert!(wait_gone(pid).await, "the check still runs");

    // Its late answer is dropped, and the connection stays.
    reads_the_readme(&session).await;
    assert_eq!(session.child_pid(), ssh, "no reconnect after a timeout");
    assert_eq!(renewer.calls(), 0);
    session.close().await;
}

#[tokio::test]
async fn a_mutating_request_is_never_resent_after_a_lost_reply() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::ok();
    let (session, _mock) = connected(dir.path(), renewer.clone(), |_| ()).await;

    // The command kills the tool server that runs it, so its answer is lost.
    let command = run("echo ran >> ../runs; kill -9 $PPID");
    let err = session.request(command, None).await.unwrap_err();
    assert_eq!(err.reason, session_reasons::OUTCOME_UNKNOWN);
    assert!(err.hint.unwrap().contains("before retrying"));

    // The next request reconnects (renewing first) and the command still ran once.
    reads_the_readme(&session).await;
    let runs = std::fs::read_to_string(dir.path().join("runs")).unwrap();
    assert_eq!(runs, "ran\n");
    assert_eq!(renewer.calls(), 1);
    assert_eq!(starts(dir.path()), 2);
    session.close().await;
}

#[tokio::test]
async fn a_request_after_a_slow_reconnect_still_has_its_whole_time() {
    let dir = TempDir::new().unwrap();
    let renewer = Arc::new(FakeRenewer {
        delay: Duration::from_secs(2),
        ..Arc::into_inner(FakeRenewer::ok()).unwrap()
    });
    let (session, _mock) = connected(dir.path(), renewer.clone(), |_| ()).await;
    let first = session.child_pid().unwrap();
    kill(first).await;
    while session.is_connected() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The renewal alone takes longer than the time a request has for its answer.
    let write = ToolOp::Write {
        path: "a.txt".into(),
        content: "x".into(),
        expected_revision: None,
    };
    session.request(write, None).await.unwrap();
    assert_eq!(renewer.calls(), 1, "renew before reconnecting");
    assert_eq!(starts(dir.path()), 2);
    assert_ne!(session.child_pid(), Some(first));
    session.close().await;
}

#[tokio::test]
async fn a_replaced_writer_session_is_surfaced_and_not_retried() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::failing(reasons::WRITER_SESSION_REPLACED);
    let (session, _mock) = connected(dir.path(), renewer.clone(), |_| ()).await;
    kill(session.child_pid().unwrap()).await;

    for _ in 0..2 {
        let err = session.request(read("README.md"), None).await.unwrap_err();
        assert_eq!(err.reason, reasons::WRITER_SESSION_REPLACED);
    }
    assert_eq!(renewer.calls(), 1, "no second renewal attempt");
    assert_eq!(starts(dir.path()), 1, "no new SSH child");
    session.close().await;
}

#[tokio::test]
async fn an_unknown_protocol_version_is_refused() {
    let dir = TempDir::new().unwrap();
    let ssh = canned_ssh(dir.path(), 99, serde_json::json!({}));
    let cfg = config(dir.path(), ssh);
    let session = WorkspaceSession::new(cfg, SESSION_ID.into(), FakeRenewer::ok());
    let err = session.connect().await.unwrap_err();
    assert_eq!(err.reason, session_reasons::PROTOCOL_MISMATCH);
    assert!(err.message.contains("99"));
    assert!(!session.is_connected());
}

#[tokio::test]
async fn connection_errors_carry_redacted_ssh_stderr() {
    let dir = TempDir::new().unwrap();
    let ssh = script(
        dir.path(),
        "echo \"Permission denied (publickey). session=$AGENT_DEVBOX_EDITOR_SESSION\" >&2; exit 255",
    );
    let cfg = config(dir.path(), ssh);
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
    let (session, _mock) = connected(dir.path(), FakeRenewer::ok(), |_| ()).await;
    let pid = session.child_pid().unwrap();
    assert!(pid_alive(pid));
    drop(session);
    assert!(wait_gone(pid).await, "ssh child {pid} survived the drop");
}

#[tokio::test]
async fn close_ends_the_child_and_later_requests_fail() {
    let dir = TempDir::new().unwrap();
    let (session, _mock) = connected(dir.path(), FakeRenewer::ok(), |_| ()).await;
    let pid = session.child_pid().unwrap();
    session.close().await;
    assert!(wait_gone(pid).await);
    let err = session.request(read("README.md"), None).await.unwrap_err();
    assert_eq!(err.reason, session_reasons::SESSION_CLOSED);
    assert_eq!(starts(dir.path()), 1);
}

#[tokio::test]
async fn an_idle_session_closes_and_reconnects_on_the_next_request() {
    let dir = TempDir::new().unwrap();
    let renewer = FakeRenewer::ok();
    let (session, _mock) = connected(dir.path(), renewer.clone(), |cfg| {
        cfg.idle_timeout = Some(Duration::from_millis(300));
    })
    .await;
    let pid = session.child_pid().unwrap();
    let port = session.local_port().unwrap();

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!session.is_connected());
    assert!(wait_gone(pid).await, "idle ssh child {pid} still running");

    reads_the_readme(&session).await;
    assert_eq!(renewer.calls(), 1, "a reconnect after idle renews first");
    assert_ne!(session.child_pid(), Some(pid));
    assert_eq!(session.local_port(), Some(port), "preview URL kept");
    session.close().await;
}
