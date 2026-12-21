//! One persistent workspace session per open app.
//!
//! A session owns exactly one child process: the SSH client running
//! `workspace-ctl tool-server` in the workspace. The same connection forwards the preview
//! port to `127.0.0.1` on this desktop. Requests and replies are single JSON lines matched by
//! `id`, so several requests can be in flight at once (a `Cancel` while a `Run` is pending).

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use agent_devbox_protocol::{
    reasons, redact_text, ToolError, ToolOp, ToolOutcome, ToolReply, ToolResult,
    EDITOR_SESSION_ENV, PREVIEW_PORT, TOOL_PROTOCOL_VERSION,
};
use futures_util::future::BoxFuture;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant as TokioInstant;

use crate::lines::{read_bounded_line, LineRead};

/// Path of the SSH client used for sessions. Defaults to `ssh` on PATH.
pub const SSH_ENV: &str = "AGENT_DEVBOX_SSH";
/// An idle chat must stop renewing the workspace lease.
pub const IDLE_SHUTDOWN: Duration = Duration::from_secs(600);
/// A screenshot reply is about 1.2 MB of base64; anything far larger is a broken helper.
const MAX_REPLY_LINE: usize = 4 * 1024 * 1024;
const STDERR_TAIL_BYTES: usize = 8 * 1024;
/// The helper's own limit for one command, and as long as the adapter waits for all checks.
const RUN_MAX_SECS: u32 = 900;

/// Lab finding (docs/phase0-report.md): inbox Windows OpenSSH stalled on piped stdin while
/// Git for Windows OpenSSH worked.
pub const SSH_CLIENT_HINT: &str = "Run `agent-devbox doctor`. On Windows, if the connection stalls, set AGENT_DEVBOX_SSH to Git for Windows OpenSSH (C:\\Program Files\\Git\\usr\\bin\\ssh.exe).";

/// `ToolError.reason` values produced by the session itself rather than the helper.
pub mod session_reasons {
    pub const CONNECTION_FAILED: &str = "connection_failed";
    pub const CONNECTION_LOST: &str = "connection_lost";
    pub const OUTCOME_UNKNOWN: &str = "outcome_unknown";
    pub const TIMEOUT: &str = "timeout";
    pub const CANCELLED: &str = "cancelled";
    pub const PROTOCOL_MISMATCH: &str = "protocol_mismatch";
    pub const SESSION_CLOSED: &str = "session_closed";
}
use session_reasons as sr;

pub fn ssh_program() -> OsString {
    match std::env::var_os(SSH_ENV) {
        Some(v) if !v.is_empty() => v,
        _ => OsString::from("ssh"),
    }
}

/// `-T -F <config> -o BatchMode=yes -o ExitOnForwardFailure=yes -L 127.0.0.1:<local>:127.0.0.1:<preview> <alias> <remote...>`
pub fn ssh_args(
    ssh_config: &Path,
    host_alias: &str,
    local_port: u16,
    remote_command: &[String],
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-T".into(),
        "-F".into(),
        ssh_config.as_os_str().to_owned(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-L".into(),
        format!("127.0.0.1:{local_port}:127.0.0.1:{PREVIEW_PORT}").into(),
        host_alias.into(),
    ];
    args.extend(remote_command.iter().map(OsString::from));
    args
}

#[derive(Debug, Clone)]
pub struct SessionTimeouts {
    /// SSH login, certificate refresh, tunnel and the `Hello` exchange.
    pub connect: Duration,
    pub request: Duration,
    /// `Save` and `Screenshot`.
    pub long: Duration,
    pub check: Duration,
    /// Added to a `Run`'s own timeout so the helper's answer arrives first.
    pub run_margin: Duration,
    /// Sent as `timeout_secs` when a `Run` names none, so both sides agree.
    pub run_default_secs: u32,
    /// How long a closing session waits for SSH to exit after its stdin closes.
    pub close_grace: Duration,
}

impl Default for SessionTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(60),
            request: Duration::from_secs(60),
            long: Duration::from_secs(180),
            check: Duration::from_secs(u64::from(RUN_MAX_SECS)),
            run_margin: Duration::from_secs(15),
            run_default_secs: 120,
            close_grace: Duration::from_secs(3),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub ssh_program: OsString,
    pub ssh_config: PathBuf,
    pub host_alias: String,
    pub remote_command: Vec<String>,
    /// `None` keeps the connection until the session closes.
    pub idle_timeout: Option<Duration>,
    pub timeouts: SessionTimeouts,
}

impl SessionConfig {
    pub fn new(ssh_program: OsString, ssh_config: PathBuf, host_alias: String) -> Self {
        Self {
            ssh_program,
            ssh_config,
            host_alias,
            remote_command: vec!["workspace-ctl".into(), "tool-server".into()],
            idle_timeout: Some(IDLE_SHUTDOWN),
            timeouts: SessionTimeouts::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelloInfo {
    pub protocol: u32,
    pub app_id: String,
    pub base_commit: String,
    pub project_root: String,
}

/// A renewed writer session, and the workspace alias it now applies to.
#[derive(Debug, Clone)]
pub struct Renewed {
    pub session_id: String,
    pub host_alias: String,
}

/// Renews the writer session (through `APP_OPEN` with `session_id`) before a reconnect.
pub trait Renewer: Send + Sync {
    fn renew(&self, current_session: String) -> BoxFuture<'static, Result<Renewed, ToolError>>;
}

/// A cancellation signal that can be raised before or after someone starts waiting.
#[derive(Clone)]
pub struct Cancel(Arc<watch::Sender<bool>>);

impl Default for Cancel {
    fn default() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
}

pub fn tool_error(reason: &str, message: impl Into<String>, hint: Option<String>) -> ToolError {
    ToolError {
        reason: reason.to_string(),
        message: message.into(),
        hint,
    }
}

/// Requests that change the workspace. A reply lost to a broken connection leaves their
/// outcome unknown, so they are never sent again automatically.
pub fn is_mutating(op: &ToolOp) -> bool {
    matches!(
        op,
        ToolOp::Write { .. }
            | ToolOp::Edit { .. }
            | ToolOp::Delete { .. }
            | ToolOp::Run { .. }
            | ToolOp::Save { .. }
            | ToolOp::Sync { .. }
    )
}

/// Requests that run project commands. The helper stops those when it gets a `Cancel` and
/// then answers the request itself.
fn is_cancellable(op: &ToolOp) -> bool {
    matches!(
        op,
        ToolOp::Run { .. } | ToolOp::Check | ToolOp::Screenshot { .. }
    )
}

fn op_name(op: &ToolOp) -> &'static str {
    match op {
        ToolOp::Hello => "hello",
        ToolOp::Read { .. } => "read",
        ToolOp::Write { .. } => "write",
        ToolOp::Edit { .. } => "edit",
        ToolOp::Delete { .. } => "delete",
        ToolOp::List { .. } => "list",
        ToolOp::Search { .. } => "search",
        ToolOp::Run { .. } => "run",
        ToolOp::Cancel { .. } => "cancel",
        ToolOp::Preview { .. } => "preview",
        ToolOp::Screenshot { .. } => "screenshot",
        ToolOp::Check => "check",
        ToolOp::Save { .. } => "save",
        ToolOp::Sync { .. } => "sync",
        ToolOp::Status => "status",
    }
}

/// This chat does not, or no longer, hold the app.
fn is_writer_session_reason(reason: &str) -> bool {
    reason == reasons::WRITER_SESSION_ACTIVE || reason == reasons::WRITER_SESSION_REPLACED
}

fn closed_error() -> ToolError {
    tool_error(
        sr::SESSION_CLOSED,
        "this app's workspace session is closed",
        Some("Call app_open again to resume editing.".into()),
    )
}

fn outcome_unknown(op: &ToolOp, detail: &str) -> ToolError {
    tool_error(
        sr::OUTCOME_UNKNOWN,
        format!(
            "the connection to the workspace closed before the {} reply arrived, so it is not known whether it took effect{detail}",
            op_name(op)
        ),
        Some(
            "Outcome unknown: read the file or check workspace_status before retrying.".into(),
        ),
    )
}

// ---------------------------------------------------------------------------------------
// Connection: one SSH child and its reader tasks
// ---------------------------------------------------------------------------------------

struct Pending {
    alive: bool,
    waiting: HashMap<u64, oneshot::Sender<ToolReply>>,
}

struct Shared {
    pending: Mutex<Pending>,
}

impl Shared {
    fn deliver(&self, reply: ToolReply) {
        let tx = lock(&self.pending).waiting.remove(&reply.id);
        // A reply nobody waits for (after a timeout or cancel) is dropped.
        if let Some(tx) = tx {
            let _ = tx.send(reply);
        }
    }

    fn mark_dead(&self) {
        let mut p = lock(&self.pending);
        p.alive = false;
        p.waiting.clear();
    }

    fn forget(&self, id: u64) {
        lock(&self.pending).waiting.remove(&id);
    }

    fn alive(&self) -> bool {
        lock(&self.pending).alive
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Tail {
    buf: Vec<u8>,
}

impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        if self.buf.len() > STDERR_TAIL_BYTES {
            let excess = self.buf.len() - STDERR_TAIL_BYTES;
            self.buf.drain(..excess);
        }
    }
}

enum SendError {
    Dead,
    Write,
    Stalled,
}

#[derive(Serialize)]
struct OutgoingRequest<'a> {
    id: u64,
    #[serde(flatten)]
    op: &'a ToolOp,
}

struct Connection {
    pid: Option<u32>,
    local_port: u16,
    child: Mutex<Option<Child>>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    shared: Arc<Shared>,
    stderr: Arc<Mutex<Tail>>,
    tasks: Vec<JoinHandle<()>>,
    hello: Mutex<Option<HelloInfo>>,
    /// Redacted from SSH stderr before it appears in an error.
    session_id: String,
}

impl Connection {
    async fn start(
        cfg: &SessionConfig,
        host_alias: &str,
        session_id: &str,
        preferred_port: Option<u16>,
        hello_id: u64,
    ) -> Result<Self, ToolError> {
        let local_port = pick_local_port(preferred_port).map_err(|e| {
            tool_error(
                sr::CONNECTION_FAILED,
                format!("no free local port for the preview forward: {e}"),
                None,
            )
        })?;
        let mut cmd = Command::new(&cfg.ssh_program);
        cmd.args(ssh_args(
            &cfg.ssh_config,
            host_alias,
            local_port,
            &cfg.remote_command,
        ))
        .env(EDITOR_SESSION_ENV, session_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        // A console program started from a windowless MCP host would otherwise open a window.
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);

        let mut child = cmd.spawn().map_err(|e| {
            tool_error(
                sr::CONNECTION_FAILED,
                format!(
                    "could not start the SSH client `{}`: {e}",
                    cfg.ssh_program.to_string_lossy()
                ),
                Some(SSH_CLIENT_HINT.into()),
            )
        })?;
        let pid = child.id();
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.start_kill();
            return Err(tool_error(
                sr::CONNECTION_FAILED,
                "the SSH client started without pipes",
                None,
            ));
        };

        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending {
                alive: true,
                waiting: HashMap::new(),
            }),
        });
        let tail = Arc::new(Mutex::new(Tail { buf: Vec::new() }));
        let tasks = vec![
            tokio::spawn(read_replies(stdout, shared.clone(), tail.clone())),
            tokio::spawn(read_stderr(stderr, tail.clone())),
        ];
        let conn = Self {
            pid,
            local_port,
            child: Mutex::new(Some(child)),
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            shared,
            stderr: tail,
            tasks,
            hello: Mutex::new(None),
            session_id: session_id.to_string(),
        };

        match conn.handshake(hello_id, cfg.timeouts.connect).await {
            Ok(hello) => {
                *lock(&conn.hello) = Some(hello);
                Ok(conn)
            }
            Err(mut err) => {
                err.message.push_str(&conn.failure_detail().await);
                if err.hint.is_none() {
                    err.hint = Some(SSH_CLIENT_HINT.into());
                }
                conn.close(Duration::from_millis(200)).await;
                Err(err)
            }
        }
    }

    async fn handshake(&self, id: u64, timeout: Duration) -> Result<HelloInfo, ToolError> {
        let deadline = TokioInstant::now() + timeout;
        let rx = match self.send(id, &ToolOp::Hello, deadline).await {
            Ok(rx) => rx,
            Err(_) => {
                return Err(tool_error(
                    sr::CONNECTION_FAILED,
                    "the SSH connection closed before the handshake",
                    None,
                ))
            }
        };
        let reply = match tokio::time::timeout_at(deadline, rx).await {
            Err(_) => {
                return Err(tool_error(
                    sr::TIMEOUT,
                    format!(
                        "the workspace tool server did not answer within {}s",
                        timeout.as_secs()
                    ),
                    None,
                ))
            }
            Ok(Err(_)) => {
                return Err(tool_error(
                    sr::CONNECTION_FAILED,
                    "the SSH connection closed during the handshake",
                    None,
                ))
            }
            Ok(Ok(reply)) => reply,
        };
        match reply.outcome {
            ToolOutcome::Err { error, .. } => Err(error),
            ToolOutcome::Ok { result, .. } => match *result {
                ToolResult::Hello {
                    protocol,
                    app_id,
                    base_commit,
                    project_root,
                    ..
                } if protocol == TOOL_PROTOCOL_VERSION => Ok(HelloInfo {
                    protocol,
                    app_id,
                    base_commit,
                    project_root,
                }),
                ToolResult::Hello { protocol, .. } => Err(tool_error(
                    sr::PROTOCOL_MISMATCH,
                    format!(
                        "the workspace helper speaks tool protocol {protocol}; this agent-devbox speaks {TOOL_PROTOCOL_VERSION}"
                    ),
                    Some("Update agent-devbox, or upgrade the workspace image so both sides match.".into()),
                )),
                _ => Err(tool_error(
                    sr::PROTOCOL_MISMATCH,
                    "the workspace helper did not answer the handshake",
                    None,
                )),
            },
        }
    }

    async fn send(
        &self,
        id: u64,
        op: &ToolOp,
        deadline: TokioInstant,
    ) -> Result<oneshot::Receiver<ToolReply>, SendError> {
        let mut line = serde_json::to_string(&OutgoingRequest { id, op })
            .expect("tool requests always serialize");
        line.push('\n');
        let (tx, rx) = oneshot::channel();
        {
            let mut p = lock(&self.shared.pending);
            if !p.alive {
                return Err(SendError::Dead);
            }
            p.waiting.insert(id, tx);
        }
        let written = tokio::time::timeout_at(deadline, async {
            let mut guard = self.stdin.lock().await;
            let Some(stdin) = guard.as_mut() else {
                return Err(SendError::Dead);
            };
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|_| SendError::Write)?;
            stdin.flush().await.map_err(|_| SendError::Write)
        })
        .await;
        match written {
            Ok(Ok(())) => Ok(rx),
            Ok(Err(e)) => {
                self.shared.forget(id);
                if matches!(e, SendError::Write) {
                    self.shared.mark_dead();
                }
                Err(e)
            }
            Err(_) => {
                // Part of the line may be in the pipe; nothing more can go on this connection.
                self.shared.mark_dead();
                Err(SendError::Stalled)
            }
        }
    }

    fn alive(&self) -> bool {
        self.shared.alive()
    }

    fn kill_now(&self) {
        self.shared.mark_dead();
        if let Some(child) = lock(&self.child).as_mut() {
            let _ = child.start_kill();
        }
    }

    /// Closes stdin so the helper and then SSH exit on their own, and kills SSH after `grace`.
    async fn close(&self, grace: Duration) {
        self.shared.mark_dead();
        if let Ok(mut stdin) = self.stdin.try_lock() {
            stdin.take();
        }
        let child = lock(&self.child).take();
        if let Some(mut child) = child {
            if tokio::time::timeout(grace, child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        }
        for task in &self.tasks {
            task.abort();
        }
    }

    /// Exit status and the redacted stderr tail, for a connection error.
    async fn failure_detail(&self) -> String {
        let mut status = None;
        for _ in 0..20 {
            let exited = match lock(&self.child).as_mut() {
                Some(child) => child.try_wait().ok().flatten(),
                None => break,
            };
            if exited.is_some() {
                status = exited;
                // Let the stderr reader drain what SSH wrote before exiting.
                tokio::time::sleep(Duration::from_millis(100)).await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let tail = String::from_utf8_lossy(&lock(&self.stderr).buf).to_string();
        let tail = redact_text(tail.trim(), &[&self.session_id]);
        let mut out = String::new();
        if let Some(status) = status {
            out.push_str(&format!(" (ssh exited: {status})"));
        }
        if !tail.is_empty() {
            out.push_str(&format!("; ssh stderr: {tail}"));
        }
        out
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let child = self
            .child
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(child) = child.as_mut() {
            let _ = child.start_kill();
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn read_replies(stdout: ChildStdout, shared: Arc<Shared>, diag: Arc<Mutex<Tail>>) {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut buf = Vec::new();
    loop {
        match read_bounded_line(&mut reader, &mut buf, MAX_REPLY_LINE).await {
            Ok(LineRead::Line) => {
                if buf.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                /// A reply of a kind this version does not know still has its `id`.
                #[derive(serde::Deserialize)]
                struct ReplyId {
                    id: u64,
                }
                if let Ok(reply) = serde_json::from_slice::<ToolReply>(&buf) {
                    shared.deliver(reply);
                } else if let Ok(ReplyId { id }) = serde_json::from_slice(&buf) {
                    let message = "the workspace helper sent a reply this agent-devbox cannot read";
                    let outcome = ToolOutcome::err("internal", message);
                    shared.deliver(ToolReply { id, outcome });
                } else {
                    // Such as a banner from a login shell.
                    lock(&diag).push(b"[agent-devbox] ignored a non-protocol line\n");
                }
            }
            // The helper bounds every reply well below this, so the stream is broken.
            Ok(LineRead::TooLong) => {
                lock(&diag).push(b"[agent-devbox] the tool server sent an oversized line\n");
                break;
            }
            Ok(LineRead::Eof) | Err(_) => break,
        }
    }
    shared.mark_dead();
}

async fn read_stderr(mut stderr: ChildStderr, tail: Arc<Mutex<Tail>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => lock(&tail).push(&chunk[..n]),
        }
    }
}

/// Binds `127.0.0.1:0` (or the previous port, so a reconnect keeps the preview URL), reads
/// the port and releases it for SSH to bind.
fn pick_local_port(preferred: Option<u16>) -> std::io::Result<u16> {
    if let Some(port) = preferred {
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            drop(listener);
            return Ok(port);
        }
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

// ---------------------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------------------

struct Inner {
    cfg: SessionConfig,
    renewer: Arc<dyn Renewer>,
    editor_session: Mutex<String>,
    host_alias: Mutex<String>,
    conn: Mutex<Option<Arc<Connection>>>,
    /// Serializes connecting and idle shutdown.
    connect_lock: tokio::sync::Mutex<()>,
    /// Set when the server refused to renew because another chat holds or took the app.
    revoked: Mutex<Option<ToolError>>,
    ever_connected: AtomicBool,
    closed: AtomicBool,
    next_id: AtomicU64,
    last_port: AtomicU16,
    last_activity: Mutex<Instant>,
    in_flight: AtomicUsize,
}

struct Activity<'a>(&'a Inner);

impl<'a> Activity<'a> {
    fn begin(inner: &'a Inner) -> Self {
        inner.in_flight.fetch_add(1, Ordering::SeqCst);
        *lock(&inner.last_activity) = Instant::now();
        Self(inner)
    }
}

impl Drop for Activity<'_> {
    fn drop(&mut self) {
        *lock(&self.0.last_activity) = Instant::now();
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Waited {
    Reply(ToolReply),
    Lost,
    Timeout,
    Cancelled,
}

impl Inner {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    fn current(&self) -> Option<Arc<Connection>> {
        lock(&self.conn).clone()
    }

    fn timeout_for(&self, op: &ToolOp) -> Duration {
        let t = &self.cfg.timeouts;
        match op {
            ToolOp::Run { timeout_secs, .. } => {
                Duration::from_secs(u64::from(timeout_secs.unwrap_or(t.run_default_secs)))
                    + t.run_margin
            }
            ToolOp::Save { .. } | ToolOp::Screenshot { .. } => t.long,
            ToolOp::Check => t.check,
            _ => t.request,
        }
    }

    async fn ensure_connected(&self) -> Result<Arc<Connection>, ToolError> {
        let _guard = self.connect_lock.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        if let Some(conn) = self.current() {
            if conn.alive() {
                return Ok(conn);
            }
        }
        let stale = lock(&self.conn).take();
        if let Some(old) = stale {
            self.last_port.store(old.local_port, Ordering::SeqCst);
            old.close(Duration::from_millis(500)).await;
        }
        if let Some(err) = lock(&self.revoked).clone() {
            return Err(err);
        }
        if self.ever_connected.load(Ordering::SeqCst) {
            let current = lock(&self.editor_session).clone();
            match self.renewer.renew(current).await {
                Ok(renewed) => {
                    *lock(&self.editor_session) = renewed.session_id;
                    *lock(&self.host_alias) = renewed.host_alias;
                }
                Err(err) => {
                    if is_writer_session_reason(&err.reason) {
                        *lock(&self.revoked) = Some(err.clone());
                    }
                    return Err(err);
                }
            }
        }
        let session_id = lock(&self.editor_session).clone();
        let host_alias = lock(&self.host_alias).clone();
        let preferred = match self.last_port.load(Ordering::SeqCst) {
            0 => None,
            p => Some(p),
        };
        let conn = Connection::start(
            &self.cfg,
            &host_alias,
            &session_id,
            preferred,
            self.next_id(),
        )
        .await?;
        self.last_port.store(conn.local_port, Ordering::SeqCst);
        self.ever_connected.store(true, Ordering::SeqCst);
        let conn = Arc::new(conn);
        *lock(&self.conn) = Some(conn.clone());
        Ok(conn)
    }

    async fn wait(
        &self,
        conn: &Connection,
        id: u64,
        op: &ToolOp,
        rx: oneshot::Receiver<ToolReply>,
        deadline: TokioInstant,
        cancel: Option<&Cancel>,
    ) -> Waited {
        let cancellable = is_cancellable(op);
        let mut cancel_sent = false;
        tokio::pin!(rx);
        loop {
            let cancelled = async {
                match cancel {
                    Some(c) if !cancel_sent => c.cancelled().await,
                    _ => std::future::pending().await,
                }
            };
            tokio::select! {
                reply = &mut rx => {
                    return match reply {
                        Ok(reply) => Waited::Reply(reply),
                        Err(_) => Waited::Lost,
                    };
                }
                _ = tokio::time::sleep_until(deadline) => {
                    conn.shared.forget(id);
                    if cancellable {
                        self.send_cancel(conn, id).await;
                    }
                    return Waited::Timeout;
                }
                _ = cancelled => {
                    if cancellable {
                        // Keep waiting: the helper answers once its commands have stopped.
                        cancel_sent = true;
                        self.send_cancel(conn, id).await;
                    } else {
                        conn.shared.forget(id);
                        return Waited::Cancelled;
                    }
                }
            }
        }
    }

    /// Best effort. The `Cancelled` reply has no waiter and is dropped.
    async fn send_cancel(&self, conn: &Connection, target: u64) {
        let deadline = TokioInstant::now() + Duration::from_secs(5);
        if let Ok(rx) = conn
            .send(self.next_id(), &ToolOp::Cancel { target }, deadline)
            .await
        {
            drop(rx);
        }
    }

    async fn request(&self, op: ToolOp, cancel: Option<&Cancel>) -> Result<ToolResult, ToolError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        let _activity = Activity::begin(self);
        let op = match op {
            ToolOp::Run {
                command,
                cwd,
                timeout_secs,
            } => ToolOp::Run {
                command,
                cwd,
                timeout_secs: Some(
                    timeout_secs
                        .unwrap_or(self.cfg.timeouts.run_default_secs)
                        .clamp(1, RUN_MAX_SECS),
                ),
            },
            other => other,
        };
        let mutating = is_mutating(&op);
        let timeout = self.timeout_for(&op);
        let mut attempts = 0;
        loop {
            attempts += 1;
            if let Some(c) = cancel {
                if c.is_cancelled() {
                    return Err(tool_error(sr::CANCELLED, "cancelled", None));
                }
            }
            let conn = self.ensure_connected().await?;
            // From here: renewing and waking the workspace has its own time limits.
            let deadline = TokioInstant::now() + timeout;
            let id = self.next_id();
            let rx = match conn.send(id, &op, deadline).await {
                Ok(rx) => rx,
                // Nothing reached the helper, so any request may go out on a new connection.
                Err(SendError::Dead) if attempts < 2 => continue,
                Err(SendError::Write) if !mutating && attempts < 2 => continue,
                Err(SendError::Write) if mutating => {
                    return Err(outcome_unknown(&op, &conn.failure_detail().await))
                }
                Err(SendError::Stalled) => {
                    let detail = conn.failure_detail().await;
                    return Err(if mutating {
                        outcome_unknown(&op, &detail)
                    } else {
                        tool_error(
                            sr::TIMEOUT,
                            format!(
                                "the SSH client stopped accepting input within {}s{detail}",
                                timeout.as_secs()
                            ),
                            Some(SSH_CLIENT_HINT.into()),
                        )
                    });
                }
                Err(_) => {
                    let detail = conn.failure_detail().await;
                    return Err(tool_error(
                        sr::CONNECTION_LOST,
                        format!("the connection to the workspace closed{detail}"),
                        Some("Try again, or call app_open to reconnect.".into()),
                    ));
                }
            };
            match self.wait(&conn, id, &op, rx, deadline, cancel).await {
                Waited::Reply(reply) => {
                    return match reply.outcome {
                        ToolOutcome::Ok { result, .. } => Ok(*result),
                        ToolOutcome::Err { error, .. } => Err(error),
                    }
                }
                Waited::Timeout => {
                    return Err(tool_error(
                        sr::TIMEOUT,
                        format!(
                            "the workspace did not answer {} within {}s",
                            op_name(&op),
                            timeout.as_secs()
                        ),
                        Some(if mutating {
                            "Outcome unknown: read the file or check workspace_status before retrying.".into()
                        } else {
                            "Try again; the session is still usable.".into()
                        }),
                    ))
                }
                Waited::Cancelled => return Err(tool_error(sr::CANCELLED, "cancelled", None)),
                Waited::Lost => {
                    let detail = conn.failure_detail().await;
                    if mutating {
                        return Err(outcome_unknown(&op, &detail));
                    }
                    if matches!(op, ToolOp::Cancel { .. }) || attempts >= 2 {
                        return Err(tool_error(
                            sr::CONNECTION_LOST,
                            format!("the connection to the workspace closed{detail}"),
                            Some("Try again, or call app_open to reconnect.".into()),
                        ));
                    }
                }
            }
        }
    }
}

/// See the module documentation. Dropping the session kills the SSH child.
pub struct WorkspaceSession {
    inner: Arc<Inner>,
    idle_task: Option<JoinHandle<()>>,
}

impl WorkspaceSession {
    /// Creates the session without connecting. Must be called inside a Tokio runtime.
    pub fn new(cfg: SessionConfig, editor_session: String, renewer: Arc<dyn Renewer>) -> Self {
        let idle = cfg.idle_timeout;
        let inner = Arc::new(Inner {
            host_alias: Mutex::new(cfg.host_alias.clone()),
            cfg,
            renewer,
            editor_session: Mutex::new(editor_session),
            conn: Mutex::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            revoked: Mutex::new(None),
            ever_connected: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            last_port: AtomicU16::new(0),
            last_activity: Mutex::new(Instant::now()),
            in_flight: AtomicUsize::new(0),
        });
        let idle_task = idle.map(|idle| tokio::spawn(idle_loop(Arc::downgrade(&inner), idle)));
        Self { inner, idle_task }
    }

    /// Connects now (if not connected) and returns the handshake.
    pub async fn connect(&self) -> Result<HelloInfo, ToolError> {
        let _activity = Activity::begin(&self.inner);
        let conn = self.inner.ensure_connected().await?;
        let hello = lock(&conn.hello).clone();
        hello.ok_or_else(|| tool_error(sr::CONNECTION_FAILED, "no handshake recorded", None))
    }

    /// Sends one request and waits for its reply. Helper errors come back as `Err` with the
    /// helper's `reason`. Raising `cancel` on a request that runs commands sends
    /// `Cancel` and keeps waiting for the helper to stop them.
    pub async fn request(
        &self,
        op: ToolOp,
        cancel: Option<&Cancel>,
    ) -> Result<ToolResult, ToolError> {
        self.inner.request(op, cancel).await
    }

    pub fn editor_session(&self) -> String {
        lock(&self.inner.editor_session).clone()
    }

    /// Adopts a writer session obtained by a fresh `APP_OPEN`. A different ID drops the
    /// current connection, whose SSH child carries the old one.
    pub async fn adopt_editor_session(&self, session_id: String, host_alias: String) {
        let _guard = self.inner.connect_lock.lock().await;
        let changed = {
            let mut current = lock(&self.inner.editor_session);
            let alias = lock(&self.inner.host_alias).clone();
            let changed = *current != session_id || alias != host_alias;
            *current = session_id;
            changed
        };
        *lock(&self.inner.host_alias) = host_alias;
        *lock(&self.inner.revoked) = None;
        if changed {
            self.inner.ever_connected.store(false, Ordering::SeqCst);
            let old = lock(&self.inner.conn).take();
            if let Some(old) = old {
                old.close(self.inner.cfg.timeouts.close_grace).await;
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        self.inner.current().is_some_and(|c| c.alive())
    }

    /// PID of the live SSH child, if any.
    pub fn child_pid(&self) -> Option<u32> {
        self.inner
            .current()
            .filter(|c| c.alive())
            .and_then(|c| c.pid)
    }

    /// Local end of the preview forward on the current connection.
    pub fn local_port(&self) -> Option<u16> {
        self.inner
            .current()
            .filter(|c| c.alive())
            .map(|c| c.local_port)
    }

    pub fn hello(&self) -> Option<HelloInfo> {
        self.inner.current().and_then(|c| lock(&c.hello).clone())
    }

    /// Closes stdin, waits briefly for SSH to exit, then kills it. Later requests fail.
    pub async fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        if let Some(task) = &self.idle_task {
            task.abort();
        }
        let conn = lock(&self.inner.conn).take();
        if let Some(conn) = conn {
            conn.close(self.inner.cfg.timeouts.close_grace).await;
        }
    }
}

impl Drop for WorkspaceSession {
    fn drop(&mut self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        if let Some(task) = &self.idle_task {
            task.abort();
        }
        let conn = lock(&self.inner.conn).take();
        if let Some(conn) = conn {
            conn.kill_now();
        }
    }
}

async fn idle_loop(inner: Weak<Inner>, idle: Duration) {
    let tick = (idle / 4).clamp(Duration::from_millis(20), Duration::from_secs(15));
    loop {
        tokio::time::sleep(tick).await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        if inner.closed.load(Ordering::SeqCst) {
            return;
        }
        if inner.in_flight.load(Ordering::SeqCst) > 0
            || lock(&inner.last_activity).elapsed() < idle
            || inner.current().is_none()
        {
            continue;
        }
        let Ok(guard) = inner.connect_lock.try_lock() else {
            continue;
        };
        // A request that started after the check above holds `in_flight` before it reads
        // the connection under `connect_lock`, so it either stops this close or reconnects.
        if inner.in_flight.load(Ordering::SeqCst) > 0 {
            continue;
        }
        let conn = lock(&inner.conn).take();
        drop(guard);
        if let Some(conn) = conn {
            conn.close(inner.cfg.timeouts.close_grace).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_args_match_the_documented_command_line() {
        let args = ssh_args(
            Path::new("/state/ssh/config"),
            "adb-01j9x7k2ab",
            40123,
            &["workspace-ctl".into(), "tool-server".into()],
        );
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            args.join(" "),
            "-T -F /state/ssh/config -o BatchMode=yes -o ExitOnForwardFailure=yes -L 127.0.0.1:40123:127.0.0.1:5173 adb-01j9x7k2ab workspace-ctl tool-server"
        );
    }

    #[test]
    fn only_reads_and_probes_are_resent() {
        assert!(is_mutating(&ToolOp::Save {
            request_id: "r".into(),
            message: None
        }));
        assert!(is_mutating(&ToolOp::Sync { force: false }));
        assert!(!is_mutating(&ToolOp::Status));
        assert!(!is_mutating(&ToolOp::Read {
            path: "a".into(),
            offset: None,
            limit: None
        }));
    }

    #[tokio::test]
    async fn cancel_raised_before_waiting_is_seen() {
        let c = Cancel::new();
        c.cancel();
        tokio::time::timeout(Duration::from_secs(1), c.cancelled())
            .await
            .unwrap();
        assert!(c.is_cancelled());
    }

    #[test]
    fn a_reconnect_prefers_the_previous_preview_port() {
        let port = pick_local_port(None).unwrap();
        assert_eq!(pick_local_port(Some(port)).unwrap(), port);
    }
}
