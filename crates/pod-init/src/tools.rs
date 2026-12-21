//! `workspace-ctl tool-server`: one `ToolRequest` per input line, exactly one `ToolReply`
//! per request on the output, one JSON object per line.
//!
//! The output carries nothing but replies: child processes get their own pipes and
//! diagnostics go to stderr. Requests run concurrently; file changes are serialized.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agent_devbox_protocol::{
    CheckResult, ToolError, ToolOp, ToolOutcome, ToolReply, ToolRequest, ToolResult,
    TOOL_PROTOCOL_VERSION,
};
use regex::Regex;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinSet;

use crate::config::{self, DEPENDENCIES_CHECK};
use crate::files;
use crate::preview;
use crate::process::{
    run_bounded, shell_command, RunEnd, RunOptions, DEFAULT_RUN_TIMEOUT_SECS, MAX_RUN_TIMEOUT_SECS,
};
use crate::project::{self, AppWorkspace, HydrateOutcome};
use crate::screenshot;
use crate::util::{internal, reason, tool_err, with_hint};

/// A request line larger than this is refused (a write carries at most 2 MiB of text,
/// which JSON escaping can roughly triple).
pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// On end of input, in-flight requests get this long to finish before they are dropped.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const CHECK_TAIL_BYTES: usize = 1024;

type Outcome = Result<ToolResult, ToolError>;

struct ToolServer {
    ws: AppWorkspace,
    /// Serializes every file-changing request in this process.
    fs_lock: Mutex<()>,
    /// Preview start and stop must not interleave.
    preview_lock: Mutex<()>,
    /// Cancellation for in-flight `Run`, `Check` and `Screenshot` requests.
    running: StdMutex<HashMap<u64, watch::Sender<bool>>>,
    /// Becomes true once the startup fill of a never-hydrated disk is over.
    ready: watch::Receiver<bool>,
}

impl ToolServer {
    fn register(&self, id: u64) -> Result<watch::Receiver<bool>, ToolError> {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if running.contains_key(&id) {
            return Err(tool_err(
                reason::INVALID_INPUT,
                format!("request {id} is already running"),
            ));
        }
        let (tx, rx) = watch::channel(false);
        running.insert(id, tx);
        Ok(rx)
    }

    fn unregister(&self, id: u64) {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    fn cancel(&self, target: u64) -> Outcome {
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        match running.get(&target) {
            Some(tx) => {
                let _ = tx.send(true);
                Ok(ToolResult::Cancelled { target })
            }
            None => Err(tool_err(
                reason::NOT_FOUND,
                format!("request {target} is not running"),
            )),
        }
    }

    fn cancel_all(&self) {
        for tx in self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            let _ = tx.send(true);
        }
    }

    async fn handle(self: Arc<Self>, op: ToolOp, cancel: Option<watch::Receiver<bool>>) -> Outcome {
        if !matches!(op, ToolOp::Cancel { .. }) {
            // A dropped sender also means startup is over.
            let _ = self.ready.clone().wait_for(|ready| *ready).await;
        }
        let root = self.ws.project_root.clone();
        match op {
            ToolOp::Hello => Ok(self.hello().await),
            ToolOp::Read {
                path,
                offset,
                limit,
            } => blocking(move || files::read(&root, &path, offset, limit)).await,
            ToolOp::Write {
                path,
                content,
                expected_revision,
            } => {
                let _guard = self.fs_lock.lock().await;
                blocking(move || files::write(&root, &path, &content, expected_revision.as_deref()))
                    .await
            }
            ToolOp::Edit {
                path,
                expected_revision,
                edits,
            } => {
                let _guard = self.fs_lock.lock().await;
                blocking(move || files::edit(&root, &path, &expected_revision, &edits)).await
            }
            ToolOp::Delete {
                path,
                expected_revision,
            } => {
                let _guard = self.fs_lock.lock().await;
                blocking(move || files::delete(&root, &path, &expected_revision)).await
            }
            ToolOp::List { path, depth } => {
                blocking(move || files::list(&root, &path, depth)).await
            }
            ToolOp::Search {
                pattern,
                glob,
                max_results,
            } => {
                blocking(move || files::search(&root, &pattern, glob.as_deref(), max_results)).await
            }
            ToolOp::Run {
                command,
                cwd,
                timeout_secs,
            } => run(&self.ws, &command, cwd.as_deref(), timeout_secs, cancel).await,
            ToolOp::Cancel { target } => self.cancel(target),
            ToolOp::Preview { action } => {
                let _guard = self.preview_lock.lock().await;
                preview::handle(&self.ws, action).await
            }
            ToolOp::Screenshot {
                path,
                width,
                height,
            } => screenshot::take(&self.ws, &path, width, height, cancel).await,
            ToolOp::Check => check(&self.ws, cancel).await,
            ToolOp::Save {
                request_id,
                message,
            } => {
                let _guard = self.fs_lock.lock().await;
                project::save(&self.ws, &request_id, message).await
            }
            ToolOp::Sync { force } => {
                let _guard = self.fs_lock.lock().await;
                project::sync(&self.ws, force).await
            }
            ToolOp::Status => project::status(&self.ws).await,
        }
    }

    async fn hello(&self) -> ToolResult {
        let base = self.ws.load_base().ok().flatten();
        let preview_port = config::load(&self.ws.project_root)
            .map(|c| c.preview_port())
            .unwrap_or(agent_devbox_protocol::PREVIEW_PORT);
        ToolResult::Hello {
            protocol: TOOL_PROTOCOL_VERSION,
            app_id: self.ws.app_id().await,
            base_commit: base.map(|b| b.commit).unwrap_or_default(),
            project_root: self.ws.project_root.display().to_string(),
            preview_port,
        }
    }
}

async fn blocking<F>(f: F) -> Outcome
where
    F: FnOnce() -> Outcome + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| internal("background task failed", e))?
}

fn timeout_of(requested: Option<u32>) -> Duration {
    let secs = requested
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_RUN_TIMEOUT_SECS)
        .min(MAX_RUN_TIMEOUT_SECS);
    Duration::from_secs(u64::from(secs))
}

fn tails(stdout: &str, stderr: &str) -> String {
    format!("--- stdout (tail) ---\n{stdout}\n--- stderr (tail) ---\n{stderr}")
}

/// `bash -lc <command>` in the project with bounded output, a timeout and cancellation.
pub async fn run(
    ws: &AppWorkspace,
    command: &str,
    cwd: Option<&str>,
    timeout_secs: Option<u32>,
    cancel: Option<watch::Receiver<bool>>,
) -> Outcome {
    if command.trim().is_empty() {
        return Err(tool_err(reason::INVALID_INPUT, "command is empty"));
    }
    let dir = files::resolve(&ws.project_root, cwd.unwrap_or(""))?;
    if !dir.abs.is_dir() {
        return Err(tool_err(
            reason::INVALID_INPUT,
            format!("cwd `{}` is not a folder in the project", dir.rel),
        ));
    }
    let timeout = timeout_of(timeout_secs);
    let cmd = shell_command(command, &dir.abs, &ws.child_env);
    let out = run_bounded(cmd, RunOptions::new(timeout), cancel)
        .await
        .map_err(|e| internal("cannot start bash", e))?;
    match out.end {
        RunEnd::Exited(exit_code) => Ok(ToolResult::Ran {
            exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
            truncated: out.truncated,
            duration_ms: out.duration.as_millis() as u64,
        }),
        RunEnd::TimedOut => Err(with_hint(
            tool_err(
                reason::TIMEOUT,
                format!(
                    "the command ran longer than {} s and was stopped with its process group.\n{}",
                    timeout.as_secs(),
                    tails(&out.stdout, &out.stderr)
                ),
            ),
            "Pass a longer timeout_secs (at most 900), or start long-running servers with the preview tool.",
        )),
        RunEnd::Cancelled => Err(tool_err(
            reason::CANCELLED,
            format!(
                "the command was cancelled and its process group stopped.\n{}",
                tails(&out.stdout, &out.stderr)
            ),
        )),
    }
}

/// The frozen-file comparison, then every `[[check]]` from `devbox.toml`.
pub async fn check(ws: &AppWorkspace, cancel: Option<watch::Receiver<bool>>) -> Outcome {
    let cfg = config::load(&ws.project_root)?;
    let entries = cfg.checks().map_err(config::invalid)?;
    let mut checks = vec![dependencies_check(ws).await];
    for entry in entries {
        let timeout = timeout_of(entry.timeout_secs);
        let cmd = shell_command(&entry.command, &ws.project_root, &ws.child_env);
        let mut opts = RunOptions::new(timeout);
        opts.tail_bytes = CHECK_TAIL_BYTES;
        let out = run_bounded(cmd, opts, cancel.clone())
            .await
            .map_err(|e| internal("cannot start bash", e))?;
        let (passed, detail) = match out.end {
            RunEnd::Exited(0) => (true, String::new()),
            RunEnd::Exited(code) => (
                false,
                format!("exit code {code}\n{}", tails(&out.stdout, &out.stderr)),
            ),
            RunEnd::TimedOut => (
                false,
                format!(
                    "timed out after {} s\n{}",
                    timeout.as_secs(),
                    tails(&out.stdout, &out.stderr)
                ),
            ),
            RunEnd::Cancelled => {
                return Err(tool_err(reason::CANCELLED, "the checks were cancelled"))
            }
        };
        checks.push(CheckResult {
            name: entry.name.clone(),
            passed,
            detail,
        });
    }
    Ok(ToolResult::Checked {
        passed: checks.iter().all(|c| c.passed),
        checks,
    })
}

async fn dependencies_check(ws: &AppWorkspace) -> CheckResult {
    let failed = |detail: String| CheckResult {
        name: DEPENDENCIES_CHECK.to_string(),
        passed: false,
        detail,
    };
    let ctx = match ws.app_context().await {
        Ok(Some(ctx)) => ctx,
        Ok(None) => {
            return CheckResult {
                name: DEPENDENCIES_CHECK.to_string(),
                passed: true,
                detail: "this workspace has no app, so no files are frozen".to_string(),
            }
        }
        Err(err) => return failed(format!("cannot read the frozen file list: {}", err.message)),
    };
    let root = ws.project_root.clone();
    let scan = match tokio::task::spawn_blocking(move || project::scan_tree(&root, false)).await {
        Ok(Ok(scan)) => scan,
        Ok(Err(e)) => return failed(format!("cannot read the project: {e}")),
        Err(e) => return failed(format!("cannot read the project: {e}")),
    };
    let problems = project::frozen_problems(&ctx, &scan);
    if problems.is_empty() {
        return CheckResult {
            name: DEPENDENCIES_CHECK.to_string(),
            passed: true,
            detail: String::new(),
        };
    }
    failed(format!(
        "{}: {}. Dependencies are fixed by the template version; restore these files and offer a supported alternative or a template upgrade request.",
        agent_devbox_protocol::reasons::DEPENDENCIES_FROZEN,
        crate::api::name_list(&problems)
    ))
}

enum Line {
    Complete(Vec<u8>),
    /// Longer than the limit; the first bytes are kept to recover the request ID.
    TooLong(Vec<u8>),
}

async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    input: &mut R,
    max: usize,
) -> std::io::Result<Option<Line>> {
    let mut line = Vec::new();
    let mut overflow = false;
    loop {
        let buf = input.fill_buf().await?;
        if buf.is_empty() {
            if line.is_empty() && !overflow {
                return Ok(None);
            }
            break;
        }
        let (chunk, found) = match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => (&buf[..pos], Some(pos)),
            None => (buf, None),
        };
        if !overflow {
            if line.len() + chunk.len() > max {
                overflow = true;
                let keep = 256usize.saturating_sub(line.len()).min(chunk.len());
                line.extend_from_slice(&chunk[..keep]);
            } else {
                line.extend_from_slice(chunk);
            }
        }
        let consumed = found.map_or(buf.len(), |pos| pos + 1);
        input.consume(consumed);
        if found.is_some() {
            break;
        }
    }
    Ok(Some(if overflow {
        Line::TooLong(line)
    } else {
        Line::Complete(line)
    }))
}

/// The request ID from a line that did not parse, so the caller still gets its reply.
fn salvage_id(prefix: &[u8]) -> u64 {
    let text = String::from_utf8_lossy(&prefix[..prefix.len().min(256)]);
    Regex::new(r#""id"\s*:\s*(\d+)"#)
        .ok()
        .and_then(|re| re.captures(&text).and_then(|c| c[1].parse().ok()))
        .unwrap_or(0)
}

fn reply(id: u64, outcome: Outcome) -> ToolReply {
    ToolReply {
        id,
        outcome: match outcome {
            Ok(result) => ToolOutcome::ok(result),
            Err(error) => ToolOutcome::Err { ok: false, error },
        },
    }
}

/// Runs the tool server until `input` ends. In-flight runs are cancelled at the end; the
/// preview keeps running because the workspace lease owns its lifetime.
pub async fn serve<R, W>(ws: AppWorkspace, mut input: R, mut output: W) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let needs_fill = ws.api.is_some() && matches!(ws.load_base(), Ok(None));
    let (ready_tx, ready) = watch::channel(!needs_fill);
    let server = Arc::new(ToolServer {
        ws,
        fs_lock: Mutex::new(()),
        preview_lock: Mutex::new(()),
        running: StdMutex::new(HashMap::new()),
        ready,
    });
    let (tx, mut rx) = mpsc::unbounded_channel::<ToolReply>();
    let writer = tokio::spawn(async move {
        while let Some(reply) = rx.recv().await {
            let mut line = match serde_json::to_vec(&reply) {
                Ok(line) => line,
                Err(e) => {
                    eprintln!("tool-server: cannot encode reply {}: {e}", reply.id);
                    continue;
                }
            };
            line.push(b'\n');
            if let Err(e) = async {
                output.write_all(&line).await?;
                output.flush().await
            }
            .await
            {
                eprintln!("tool-server: output closed: {e}");
                break;
            }
        }
    });

    // A disk that was never filled (init could not reach the API) is filled before any
    // request runs. Never over a project that has files.
    if needs_fill {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            match project::hydrate(&server.ws).await {
                Ok(HydrateOutcome::Hydrated { commit, files }) => {
                    eprintln!("tool-server: filled the project from draft {commit} ({files} files)")
                }
                Ok(_) => {}
                Err(e) => eprintln!("tool-server: could not fill the project: {}", e.message),
            }
            let _ = ready_tx.send(true);
        });
    }

    let mut tasks = JoinSet::new();
    loop {
        let line = match read_line_bounded(&mut input, MAX_REQUEST_BYTES).await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(e) => {
                eprintln!("tool-server: input failed: {e}");
                break;
            }
        };
        while tasks.try_join_next().is_some() {}
        let bytes = match line {
            Line::Complete(bytes) => bytes,
            Line::TooLong(prefix) => {
                let _ = tx.send(reply(
                    salvage_id(&prefix),
                    Err(tool_err(
                        reason::INVALID_INPUT,
                        format!("the request is larger than {MAX_REQUEST_BYTES} bytes"),
                    )),
                ));
                continue;
            }
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let request: ToolRequest = match serde_json::from_slice(&bytes) {
            Ok(request) => request,
            Err(e) => {
                let _ = tx.send(reply(
                    salvage_id(&bytes),
                    Err(tool_err(
                        reason::INVALID_INPUT,
                        format!("the request is not a valid tool request: {e}"),
                    )),
                ));
                continue;
            }
        };
        let id = request.id;
        let cancellable = matches!(
            request.op,
            ToolOp::Run { .. } | ToolOp::Check | ToolOp::Screenshot { .. }
        );
        // Registered before the task starts so a Cancel read next always finds it.
        let cancel = if cancellable {
            match server.register(id) {
                Ok(rx) => Some(rx),
                Err(err) => {
                    let _ = tx.send(reply(id, Err(err)));
                    continue;
                }
            }
        } else {
            None
        };
        let server = Arc::clone(&server);
        let tx = tx.clone();
        tasks.spawn(async move {
            let outcome = Arc::clone(&server).handle(request.op, cancel).await;
            if cancellable {
                server.unregister(id);
            }
            let _ = tx.send(reply(id, outcome));
        });
    }

    server.cancel_all();
    let drained = tokio::time::timeout(SHUTDOWN_GRACE, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
    drop(tx);
    let _ = writer.await;
    Ok(())
}

/// Reads requests from stdin and writes replies to stdout until stdin ends.
pub async fn serve_stdio(ws: AppWorkspace) -> anyhow::Result<()> {
    serve(
        ws,
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

/// Text for `workspace-ctl` when a tool error ends a one-shot command.
pub fn describe_error(err: &ToolError) -> String {
    let mut out = format!("error ({}): {}", err.reason, err.message);
    if let Some(hint) = &err.hint {
        out.push_str(&format!("\nhint: {hint}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use agent_devbox_protocol::{reasons, PreviewAction, TextEdit, ToolOutcome};
    use base64::Engine as _;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};

    use super::*;
    use crate::process::{is_running, signal_group_blocking};
    use crate::test_support::{app_context, snapshot, spawn_api, test_env, Fixture, MockApi};

    /// Drives `serve` over in-memory pipes and counts every output line.
    struct Harness {
        input: Option<DuplexStream>,
        output: Lines<BufReader<DuplexStream>>,
        task: tokio::task::JoinHandle<anyhow::Result<()>>,
        next_id: u64,
        sent: usize,
        received: usize,
        early: HashMap<u64, ToolReply>,
    }

    impl Harness {
        fn start(ws: AppWorkspace) -> Self {
            let (client_in, server_in) = tokio::io::duplex(1 << 20);
            let (server_out, client_out) = tokio::io::duplex(1 << 20);
            let task = tokio::spawn(serve(ws, BufReader::new(server_in), server_out));
            Self {
                input: Some(client_in),
                output: BufReader::new(client_out).lines(),
                task,
                next_id: 1,
                sent: 0,
                received: 0,
                early: HashMap::new(),
            }
        }

        async fn send_raw(&mut self, line: &str) {
            let input = self.input.as_mut().unwrap();
            input.write_all(line.as_bytes()).await.unwrap();
            input.write_all(b"\n").await.unwrap();
            self.sent += 1;
        }

        async fn send(&mut self, op: ToolOp) -> u64 {
            let id = self.next_id;
            self.next_id += 1;
            let line = serde_json::to_string(&ToolRequest { id, op }).unwrap();
            self.send_raw(&line).await;
            id
        }

        async fn next_reply(&mut self) -> ToolReply {
            let line = tokio::time::timeout(Duration::from_secs(60), self.output.next_line())
                .await
                .expect("reply within 60 s")
                .unwrap()
                .expect("output still open");
            self.received += 1;
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("not a reply: {line}: {e}"))
        }

        async fn recv(&mut self, id: u64) -> ToolReply {
            if let Some(reply) = self.early.remove(&id) {
                return reply;
            }
            loop {
                let reply = self.next_reply().await;
                if reply.id == id {
                    return reply;
                }
                self.early.insert(reply.id, reply);
            }
        }

        async fn call(&mut self, op: ToolOp) -> Outcome {
            let id = self.send(op).await;
            outcome(self.recv(id).await)
        }

        /// Closes the input and returns once the server exits, checking that every
        /// request got exactly one line and nothing else was written.
        async fn finish(mut self) {
            drop(self.input.take());
            while let Some(line) = self.output.next_line().await.unwrap() {
                self.received += 1;
                serde_json::from_str::<ToolReply>(&line)
                    .unwrap_or_else(|e| panic!("not a reply: {line}: {e}"));
            }
            self.task.await.unwrap().unwrap();
            assert_eq!(self.received, self.sent, "one reply line per request");
        }
    }

    fn outcome(reply: ToolReply) -> Outcome {
        match reply.outcome {
            ToolOutcome::Ok { ok: true, result } => Ok(*result),
            ToolOutcome::Err { ok: false, error } => Err(error),
            other => panic!("inconsistent ok flag: {other:?}"),
        }
    }

    fn written(outcome: Outcome) -> String {
        match outcome {
            Ok(ToolResult::Written { revision, .. }) => revision,
            other => panic!("{other:?}"),
        }
    }

    fn edit_op(path: &str, revision: &str, edits: &[(&str, &str, bool)]) -> ToolOp {
        ToolOp::Edit {
            path: path.into(),
            expected_revision: revision.into(),
            edits: edits
                .iter()
                .map(|(old, new, all)| TextEdit {
                    old: (*old).into(),
                    new: (*new).into(),
                    replace_all: *all,
                })
                .collect(),
        }
    }

    fn write_op(path: &str, content: &str, revision: Option<&str>) -> ToolOp {
        ToolOp::Write {
            path: path.into(),
            content: content.into(),
            expected_revision: revision.map(str::to_string),
        }
    }

    fn run_op(command: &str, timeout_secs: Option<u32>) -> ToolOp {
        ToolOp::Run {
            command: command.into(),
            cwd: None,
            timeout_secs,
        }
    }

    #[tokio::test]
    async fn twenty_edits_leave_exact_bytes_and_one_line_per_reply() {
        let fx = Fixture::new(None);
        let mut h = Harness::start(fx.ws.clone());

        let hello = h.call(ToolOp::Hello).await.unwrap();
        assert!(matches!(
            hello,
            ToolResult::Hello {
                protocol: 1,
                preview_port: 5173,
                ..
            }
        ));

        // 1-3: a CRLF file, edited with LF text, keeps CRLF.
        let mut crlf = written(
            h.call(write_op(
                "win/notes.txt",
                "alpha\r\nbeta\r\ngamma\r\n",
                None,
            ))
            .await,
        );
        crlf = written(
            h.call(edit_op(
                "win/notes.txt",
                &crlf,
                &[("beta\ngamma", "beta\nbeta2\ngamma", false)],
            ))
            .await,
        );
        crlf = written(
            h.call(edit_op(
                "win/notes.txt",
                &crlf,
                &[("alpha", "Alpha", false)],
            ))
            .await,
        );

        // 4-8: multi-line source with tabs and non-ASCII text.
        let mut src = written(
            h.call(write_op(
                "src/app.py",
                "def main():\n\tprint('hello')\n\treturn 0\n",
                None,
            ))
            .await,
        );
        src = written(
            h.call(edit_op(
                "src/app.py",
                &src,
                &[("'hello'", "'héllo wörld ✓'", false)],
            ))
            .await,
        );
        src = written(
            h.call(edit_op(
                "src/app.py",
                &src,
                &[("\treturn 0\n", "\tvalue = '日本語'\n\treturn 0\n", false)],
            ))
            .await,
        );
        src = written(
            h.call(edit_op(
                "src/app.py",
                &src,
                &[
                    ("def main", "def run", false),
                    ("return 0", "return 1", false),
                ],
            ))
            .await,
        );
        src = written(
            h.call(edit_op("src/app.py", &src, &[("\t", "    ", true)]))
                .await,
        );

        // 9-10: an edit that matches twice and a stale revision change nothing.
        let err = h
            .call(edit_op("src/app.py", &src, &[("    ", "\t", false)]))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("edit 0") && err.message.contains("3 times"),
            "{err:?}"
        );
        let err = h
            .call(write_op("src/app.py", "clobber", Some("sha256:00")))
            .await
            .unwrap_err();
        assert_eq!(err.reason, reasons::REVISION_MISMATCH);

        // 11-12: a file written then deleted.
        let tmp_rev = written(h.call(write_op("scratch.txt", "temporary", None)).await);
        assert!(matches!(
            h.call(ToolOp::Delete {
                path: "scratch.txt".into(),
                expected_revision: tmp_rev
            })
            .await,
            Ok(ToolResult::Deleted { .. })
        ));

        // 13-15: replace a whole file, then expected_revision None on it fails.
        let mut cfg = written(
            h.call(write_op("config/settings.json", "{\n  \"a\": 1\n}\n", None))
                .await,
        );
        cfg = written(
            h.call(write_op(
                "config/settings.json",
                "{\n  \"a\": 2,\n  \"b\": \"ü\"\n}\n",
                Some(&cfg),
            ))
            .await,
        );
        let err = h
            .call(write_op("config/settings.json", "{}", None))
            .await
            .unwrap_err();
        assert_eq!(err.reason, reasons::REVISION_MISMATCH);

        // 16-18: escapes are refused.
        for path in ["../outside.txt", "/etc/passwd"] {
            let err = h.call(write_op(path, "x", None)).await.unwrap_err();
            assert_eq!(err.reason, reasons::PATH_OUTSIDE_PROJECT, "{path}");
        }
        std::os::unix::fs::symlink(fx.tmp.path(), fx.path("out")).unwrap();
        let err = h
            .call(write_op("out/evil.txt", "x", None))
            .await
            .unwrap_err();
        assert_eq!(err.reason, reasons::PATH_OUTSIDE_PROJECT);

        // 19-20: reads see the final revisions.
        let read = h
            .call(ToolOp::Read {
                path: "win/notes.txt".into(),
                offset: None,
                limit: None,
            })
            .await
            .unwrap();
        let ToolResult::File {
            revision,
            content,
            total_lines,
            ..
        } = read
        else {
            panic!()
        };
        assert_eq!(revision, crlf);
        assert_eq!(content, "Alpha\r\nbeta\r\nbeta2\r\ngamma\r\n");
        assert_eq!(total_lines, 4);
        let read = h
            .call(ToolOp::Read {
                path: "config/settings.json".into(),
                offset: Some(2),
                limit: Some(1),
            })
            .await
            .unwrap();
        assert!(
            matches!(read, ToolResult::File { ref revision, ref content, .. } if *revision == cfg && content == "  \"a\": 2,\n")
        );
        assert_eq!(h.sent, 21);
        h.finish().await;

        assert_eq!(
            fs::read(fx.path("win/notes.txt")).unwrap(),
            b"Alpha\r\nbeta\r\nbeta2\r\ngamma\r\n"
        );
        assert_eq!(
            fs::read_to_string(fx.path("src/app.py")).unwrap(),
            "def run():\n    print('héllo wörld ✓')\n    value = '日本語'\n    return 1\n"
        );
        assert_eq!(
            fs::read_to_string(fx.path("config/settings.json")).unwrap(),
            "{\n  \"a\": 2,\n  \"b\": \"ü\"\n}\n"
        );
        assert!(!fx.path("scratch.txt").exists());
        assert!(!fx.tmp.path().join("outside.txt").exists());
        assert!(!fx.tmp.path().join("evil.txt").exists());
        let files: Vec<String> = crate::test_support::tree(fx.root()).into_keys().collect();
        assert_eq!(
            files,
            ["config/settings.json", "src/app.py", "win/notes.txt"]
        );
    }

    #[tokio::test]
    async fn malformed_requests_still_get_one_reply() {
        let fx = Fixture::new(None);
        let mut h = Harness::start(fx.ws.clone());
        h.send_raw(r#"{"id":41,"op":"no_such_op"}"#).await;
        let reply = h.next_reply().await;
        assert_eq!(reply.id, 41);
        assert_eq!(outcome(reply).unwrap_err().reason, "invalid_input");
        h.send_raw("not json").await;
        let reply = h.next_reply().await;
        assert_eq!(reply.id, 0);
        h.finish().await;
    }

    #[tokio::test]
    async fn run_reports_exit_code_and_tails_without_the_token() {
        let fx = Fixture::new(None);
        let home = fx.tmp.path().join("home");
        let ws = fx.ws.clone().with_child_env(test_env(
            &home,
            &[
                ("AGENT_DEVBOX_POD_TOKEN", "s3cr3t-token-value"),
                (
                    "AGENT_DEVBOX_POD_TOKEN_FILE",
                    "/run/agent-devbox/ssh/workspace_token",
                ),
                ("VISIBLE_SETTING", "yes"),
            ],
        ));
        fs::create_dir_all(fx.path("sub")).unwrap();
        let mut h = Harness::start(ws);
        let ran = h
            .call(ToolOp::Run {
                command: "pwd; echo out; echo err >&2; env; exit 3".into(),
                cwd: Some("sub".into()),
                timeout_secs: None,
            })
            .await
            .unwrap();
        let ToolResult::Ran {
            exit_code,
            stdout,
            stderr,
            truncated,
            ..
        } = ran
        else {
            panic!()
        };
        assert_eq!(exit_code, 3);
        assert!(stdout.starts_with(&format!(
            "{}\nout\n",
            fx.path("sub").canonicalize().unwrap().display()
        )));
        assert_eq!(stderr, "err\n");
        assert!(!truncated);
        assert!(stdout.contains("VISIBLE_SETTING=yes"));
        assert!(!stdout.contains("s3cr3t-token-value"));
        assert!(!stdout.contains("TOKEN"));

        let err = h
            .call(ToolOp::Run {
                command: "true".into(),
                cwd: Some("../".into()),
                timeout_secs: None,
            })
            .await
            .unwrap_err();
        assert_eq!(err.reason, reasons::PATH_OUTSIDE_PROJECT);
        h.finish().await;
    }

    async fn wait_gone(pid: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !is_running(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group() {
        let fx = Fixture::new(None);
        let pid_file = fx.tmp.path().join("bg.pid");
        let mut h = Harness::start(fx.ws.clone());
        let err = h
            .call(run_op(
                &format!(
                    "sleep 60 & echo $! > {}; echo started; wait",
                    pid_file.display()
                ),
                Some(1),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.reason, "timeout");
        assert!(err.message.contains("started"), "{}", err.message);
        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = wait_gone(pid).await;
        if !gone {
            signal_group_blocking(pid, "KILL");
        }
        assert!(gone, "background child {pid} survived the timeout");
        h.finish().await;
    }

    #[tokio::test]
    async fn cancel_stops_a_run_in_flight_and_reads_are_not_blocked() {
        let fx = Fixture::new(None);
        fx.write("a.txt", b"hello\n");
        let marker = fx.tmp.path().join("started");
        let pid_file = fx.tmp.path().join("sleep.pid");
        let mut h = Harness::start(fx.ws.clone());

        let run_id = h
            .send(run_op(
                &format!(
                    "sleep 60 & echo $! > {}; touch {}; wait",
                    pid_file.display(),
                    marker.display()
                ),
                Some(120),
            ))
            .await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "the run never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // A read completes while the run sleeps.
        let read_id = h
            .send(ToolOp::Read {
                path: "a.txt".into(),
                offset: None,
                limit: None,
            })
            .await;
        let first = h.next_reply().await;
        assert_eq!(first.id, read_id);
        assert!(outcome(first).is_ok());

        let cancel_id = h.send(ToolOp::Cancel { target: run_id }).await;
        let cancelled = outcome(h.recv(cancel_id).await).unwrap();
        assert_eq!(cancelled, ToolResult::Cancelled { target: run_id });
        let err = outcome(h.recv(run_id).await).unwrap_err();
        assert_eq!(err.reason, "cancelled");
        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            wait_gone(pid).await,
            "background child {pid} survived the cancel"
        );

        let err = h.call(ToolOp::Cancel { target: run_id }).await.unwrap_err();
        assert_eq!(err.reason, "not_found");
        h.finish().await;
    }

    #[tokio::test]
    async fn end_of_input_cancels_runs_and_exits() {
        let fx = Fixture::new(None);
        let pid_file = fx.tmp.path().join("sleep.pid");
        let mut h = Harness::start(fx.ws.clone());
        h.send(run_op(
            &format!("echo $$ > {}; exec sleep 60", pid_file.display()),
            Some(120),
        ))
        .await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while fs::read_to_string(&pid_file).map_or(true, |s| s.trim().is_empty()) {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let started = Instant::now();
        h.finish().await;
        assert!(started.elapsed() < Duration::from_secs(20));
        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(wait_gone(pid).await);
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn has_python() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// Kills a preview the test started if an assertion fails first.
    struct PreviewGuard(std::path::PathBuf);

    impl Drop for PreviewGuard {
        fn drop(&mut self) {
            if let Ok(raw) = fs::read(&self.0) {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                    if let Some(pid) = v["pid"].as_u64() {
                        signal_group_blocking(pid as u32, "KILL");
                    }
                }
            }
        }
    }

    fn preview_pid(fx: &Fixture) -> u32 {
        let raw = fs::read(fx.ws.state_path("preview.json")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&raw).unwrap()["pid"]
            .as_u64()
            .unwrap() as u32
    }

    #[tokio::test]
    async fn preview_starts_once_survives_a_reconnect_and_stops() {
        if !has_python() {
            eprintln!("skipping: python3 is not installed");
            return;
        }
        let fx = Fixture::new(None);
        let port = free_port();
        fx.write(
            "devbox.toml",
            format!(
                "[preview]\ncommand = \"exec python3 -m http.server $PORT --bind 127.0.0.1\"\nport = {port}\n"
            )
            .as_bytes(),
        );
        fx.write("index.html", b"<h1>hi</h1>");
        let _guard = PreviewGuard(fx.ws.state_path("preview.json"));
        let ws = fx.ws.clone().with_preview_wait(Duration::from_secs(30));

        let mut h = Harness::start(ws.clone());
        let started = h
            .call(ToolOp::Preview {
                action: PreviewAction::Start,
            })
            .await
            .unwrap();
        assert!(
            matches!(started, ToolResult::Preview { running: true, healthy: true, port: p, .. } if p == port),
            "{started:?}"
        );
        let pid = preview_pid(&fx);
        let again = h
            .call(ToolOp::Preview {
                action: PreviewAction::Start,
            })
            .await
            .unwrap();
        assert!(matches!(
            again,
            ToolResult::Preview {
                running: true,
                healthy: true,
                ..
            }
        ));
        assert_eq!(preview_pid(&fx), pid, "a second start is a no-op");
        h.finish().await;
        assert!(is_running(pid), "the preview outlives the tool server");

        let mut h = Harness::start(ws);
        let status = h
            .call(ToolOp::Preview {
                action: PreviewAction::Status,
            })
            .await
            .unwrap();
        let ToolResult::Preview {
            running,
            healthy,
            log_tail,
            ..
        } = status
        else {
            panic!()
        };
        assert!(running && healthy);
        assert!(log_tail.contains("GET /"), "{log_tail}");
        let again = h
            .call(ToolOp::Preview {
                action: PreviewAction::Start,
            })
            .await
            .unwrap();
        assert!(matches!(
            again,
            ToolResult::Preview {
                running: true,
                healthy: true,
                ..
            }
        ));
        assert_eq!(
            preview_pid(&fx),
            pid,
            "the reconnected server found the running preview"
        );
        let stopped = h
            .call(ToolOp::Preview {
                action: PreviewAction::Stop,
            })
            .await
            .unwrap();
        assert!(
            matches!(
                stopped,
                ToolResult::Preview {
                    running: false,
                    healthy: false,
                    ..
                }
            ),
            "{stopped:?}"
        );
        assert!(wait_gone(pid).await);
        assert!(!fx.ws.state_path("preview.json").exists());
        h.finish().await;
    }

    #[tokio::test]
    async fn preview_failures_are_reported_with_the_log() {
        let fx = Fixture::new(None);
        let port = free_port();
        fx.write(
            "devbox.toml",
            format!("[preview]\ncommand = \"echo boom >&2; exit 2\"\nport = {port}\n").as_bytes(),
        );
        let mut h = Harness::start(fx.ws.clone().with_preview_wait(Duration::from_secs(10)));
        let err = h
            .call(ToolOp::Preview {
                action: PreviewAction::Start,
            })
            .await
            .unwrap_err();
        assert_eq!(err.reason, "runtime_error");
        assert!(err.message.contains("boom"), "{}", err.message);

        fx.write("devbox.toml", b"[preview\n");
        let err = h
            .call(ToolOp::Preview {
                action: PreviewAction::Start,
            })
            .await
            .unwrap_err();
        assert_eq!(err.reason, "invalid_input");
        assert!(err.message.starts_with("devbox.toml:"));
        h.finish().await;
    }

    /// Serves a tiny page on a free port for the screenshot tests.
    async fn page_server() -> u16 {
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async { axum::response::Html("<h1>Bond tracker</h1>") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        port
    }

    #[tokio::test]
    async fn oversize_screenshots_are_retried_smaller() {
        let fx = Fixture::new(None);
        let port = page_server().await;
        fx.write(
            "devbox.toml",
            format!("[preview]\ncommand = \"true\"\nport = {port}\n").as_bytes(),
        );
        let bin = fx.tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("fake-chromium");
        fs::write(
            &fake,
            r#"#!/bin/bash
for a in "$@"; do
  case "$a" in
    --window-size=*) size="${a#--window-size=}" ;;
    --screenshot=*) out="${a#--screenshot=}" ;;
  esac
done
echo "$size" >> "$(dirname "$0")/sizes.log"
echo '[1220/101010.1:INFO:CONSOLE(1)] "Uncaught TypeError: boom", source: http://127.0.0.1/ (1)' >&2
printf '\x89PNG\r\n\x1a\n' > "$out"
if [ "${size%,*}" -gt 1000 ]; then head -c 1000000 /dev/zero >> "$out"; else head -c 64 /dev/zero >> "$out"; fi
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let home = fx.tmp.path().join("home");
        let ws = fx
            .ws
            .clone()
            .with_child_env(test_env(&home, &[("ADB_CHROMIUM", fake.to_str().unwrap())]));

        let mut h = Harness::start(ws);
        let shot = h
            .call(ToolOp::Screenshot {
                path: "/".into(),
                width: None,
                height: None,
            })
            .await
            .unwrap();
        let ToolResult::Screenshot {
            mime,
            data_b64,
            width,
            height,
            page_errors,
        } = shot
        else {
            panic!()
        };
        assert_eq!(mime, "image/png");
        assert_eq!((width, height), (960, 600));
        let png = base64::engine::general_purpose::STANDARD
            .decode(data_b64)
            .unwrap();
        assert!(png.len() <= agent_devbox_protocol::limits::MAX_SCREENSHOT_BYTES);
        assert_eq!(page_errors.len(), 1);
        assert!(page_errors[0].contains("boom"));
        assert_eq!(
            fs::read_to_string(bin.join("sizes.log")).unwrap(),
            "1280,800\n960,600\n"
        );
        assert_eq!(
            fs::read_dir(fx.ws.state_path("screenshots"))
                .unwrap()
                .count(),
            0
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn screenshot_uses_chromium_when_present_or_says_setup_required() {
        let fx = Fixture::new(None);
        let port = page_server().await;
        fx.write(
            "devbox.toml",
            format!("[preview]\ncommand = \"true\"\nport = {port}\n").as_bytes(),
        );
        let home = fx.tmp.path().join("home");
        // ADB_CHROMIUM from the test's own environment points at a browser outside PATH.
        let explicit = std::env::var("ADB_CHROMIUM").ok().filter(|v| !v.is_empty());
        let extra: Vec<(&str, &str)> = explicit
            .as_deref()
            .map(|b| vec![("ADB_CHROMIUM", b)])
            .unwrap_or_default();
        let ws = fx.ws.clone().with_child_env(test_env(&home, &extra));
        let browser = screenshot::find_browser(&ws.child_env);

        let mut h = Harness::start(ws);
        let result = h
            .call(ToolOp::Screenshot {
                path: "/".into(),
                width: Some(800),
                height: Some(600),
            })
            .await;
        match browser {
            Ok(path) => {
                let ToolResult::Screenshot {
                    data_b64, width, ..
                } = result.unwrap_or_else(|e| panic!("{} failed: {e:?}", path.display()))
                else {
                    panic!()
                };
                let png = base64::engine::general_purpose::STANDARD
                    .decode(data_b64)
                    .unwrap();
                assert!(png.starts_with(b"\x89PNG"));
                assert!(png.len() <= agent_devbox_protocol::limits::MAX_SCREENSHOT_BYTES);
                assert_eq!(width, 800);
            }
            Err(_) => {
                eprintln!("no Chromium on PATH: checking the setup_required error");
                assert_eq!(result.unwrap_err().reason, "setup_required");
            }
        }
        h.finish().await;
    }

    #[tokio::test]
    async fn check_aggregates_results_and_fails_on_frozen_files() {
        let lock = b"lockfile v1\n";
        let draft = snapshot("c1", &[("package-lock.json", lock, false)]);
        let state = MockApi::new(
            Some(app_context(&draft, &[("package-lock.json", lock)])),
            draft,
        );
        let url = spawn_api(state).await;
        let fx = Fixture::new(Some(&url));
        project::hydrate(&fx.ws).await.unwrap();
        fx.write(
            "devbox.toml",
            br#"
[[check]]
name = "types"
command = "echo fine"

[[check]]
name = "tests"
command = "echo bad-output >&2; exit 3"
"#,
        );
        let mut h = Harness::start(fx.ws.clone());
        let ToolResult::Checked { passed, checks } = h.call(ToolOp::Check).await.unwrap() else {
            panic!()
        };
        assert!(!passed);
        let summary: Vec<(&str, bool)> =
            checks.iter().map(|c| (c.name.as_str(), c.passed)).collect();
        assert_eq!(
            summary,
            [("dependencies", true), ("types", true), ("tests", false)]
        );
        assert!(checks[2].detail.contains("exit code 3"));
        assert!(checks[2].detail.contains("bad-output"));

        fx.write(
            "devbox.toml",
            b"[[check]]\nname = \"types\"\ncommand = \"true\"\n",
        );
        let ToolResult::Checked { passed, .. } = h.call(ToolOp::Check).await.unwrap() else {
            panic!()
        };
        assert!(passed);

        fx.write("package-lock.json", b"lockfile v2\n");
        let ToolResult::Checked { passed, checks } = h.call(ToolOp::Check).await.unwrap() else {
            panic!()
        };
        assert!(!passed);
        assert!(!checks[0].passed);
        assert!(checks[0].detail.contains("package-lock.json (changed)"));
        assert!(checks[0].detail.contains("dependencies_frozen"));
        h.finish().await;
    }

    #[tokio::test]
    async fn status_save_and_sync_through_the_loop() {
        let draft = snapshot("c1", &[("README.md", b"# hi\n", false)]);
        let state = MockApi::new(Some(app_context(&draft, &[])), draft);
        let url = spawn_api(state.clone()).await;
        let fx = Fixture::new(Some(&url));
        // The loop fills an empty disk that was never hydrated.
        let mut h = Harness::start(fx.ws.clone());
        let ToolResult::Status {
            dirty,
            base_commit,
            app_id,
            ..
        } = h.call(ToolOp::Status).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (dirty, base_commit.as_str(), app_id.as_str()),
            (false, "c1", "a1b2c3d4e5f6")
        );
        let ToolResult::File { revision, .. } = h
            .call(ToolOp::Read {
                path: "README.md".into(),
                offset: None,
                limit: None,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        written(
            h.call(write_op("README.md", "# hello\n", Some(&revision)))
                .await,
        );
        let ToolResult::Status { dirty, changed, .. } = h.call(ToolOp::Status).await.unwrap()
        else {
            panic!()
        };
        assert!(dirty);
        assert_eq!(changed, ["M README.md"]);
        let err = h.call(ToolOp::Sync { force: false }).await.unwrap_err();
        assert_eq!(err.reason, reasons::WORKSPACE_DIRTY);
        let ToolResult::Saved(resp) = h
            .call(ToolOp::Save {
                request_id: "r1".into(),
                message: Some("hello".into()),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(resp.commit, "c2");
        let ToolResult::Hello { base_commit, .. } = h.call(ToolOp::Hello).await.unwrap() else {
            panic!()
        };
        assert_eq!(base_commit, "c2");
        assert!(matches!(
            h.call(ToolOp::Sync { force: false }).await.unwrap(),
            ToolResult::Synced { files: 1, .. }
        ));
        h.finish().await;
    }
}
