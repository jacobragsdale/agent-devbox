//! `agent-devbox mcp`: a stdio MCP server for desktop agents.
//!
//! JSON-RPC 2.0, one message per line. Stdout carries protocol messages only; diagnostics go
//! to stderr. Every workspace tool names its `app` explicitly: there is no current app, and
//! a tool for an app this chat has not opened with `app_open` fails instead of opening it.
//!
//! One process may serve several chats (OpenCode starts one per project folder and shares it),
//! so everything a chat owns is keyed by its chat key and the app ID; see [`ChatKey`].

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_devbox_protocol::limits::{MAX_SCREENSHOT_BYTES, MAX_TOOL_TEXT_BYTES};
use agent_devbox_protocol::{
    is_valid_project_path, is_valid_slug, reasons, AccessChangeRequest, AccessScope,
    AppCreateRequest, AppOpenRequest, AppRestoreRequest, AppSummary, ConfirmationRequired,
    ExitCode, PodStopRequest, PreviewAction, ReleaseCreateRequest, ReleasePromoteRequest,
    RollbackRequest, SaveStatus, TextEdit, ToolError, ToolOp, ToolResult,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::apps::{fit_list, save_summary, shorten};
use crate::client::ApiClient;
use crate::config::parse_env_id;
use crate::error::CliError;
use crate::explain::explain_tool;
use crate::ids::{request_id_or_new, validate_app_ref, validate_commit};
use crate::lines::{read_bounded_line, LineRead};
use crate::output::write_stderr_line;
use crate::session::{ssh_program, Cancel, WorkspaceSession, IDLE_SHUTDOWN};
use crate::workspace::{cli_reason, current_exe, open_app, start_session, APP_START_WAIT};

/// Newest first. A client asking for another version gets the newest.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// A `write_file` of the largest saved file, JSON-escaped, fits well within this.
const MAX_MESSAGE_LINE: usize = 4 * 1024 * 1024;

const INSTRUCTIONS: &str = "Tools for building and publishing small internal web apps, each in its own private workspace. Every step is a tool here; never ask the person to run a command. Start with app_status (or app_list) to learn where an app stands. To create one, find the person's environment with env_list and env_check, then app_create. Call app_open before any file, command, preview, check or save tool; every one of those needs `app`. Read a file before changing it and pass its revision back. Save with a plain-language message once a change works. deploy_dev builds a saved version for private review. release_request, release_rollback and access_grant never take effect by themselves: they return a page the owner must confirm in their browser.";

#[derive(Debug, Clone)]
pub struct McpConfig {
    pub state_dir: PathBuf,
    /// The `agent-devbox` written into the managed SSH config (ProxyCommand, Match exec).
    pub exe_path: PathBuf,
    pub ssh_program: OsString,
    pub idle_timeout: Option<Duration>,
    pub workspace_wait: Duration,
    /// Time in-flight calls get to finish after stdin closes or a signal arrives.
    pub shutdown_grace: Duration,
}

impl McpConfig {
    pub fn from_env(state_dir: PathBuf) -> Result<Self, CliError> {
        Ok(Self {
            state_dir,
            exe_path: current_exe()?,
            ssh_program: ssh_program(),
            idle_timeout: Some(IDLE_SHUTDOWN),
            workspace_wait: APP_START_WAIT,
            shutdown_grace: Duration::from_secs(5),
        })
    }
}

/// Runs the server on the process's stdin and stdout until EOF, SIGTERM or Ctrl-C.
pub async fn run_stdio(client: ApiClient, state_dir: PathBuf) -> ExitCode {
    let cfg = match McpConfig::from_env(state_dir) {
        Ok(cfg) => cfg,
        Err(err) => {
            write_stderr_line(&format!("agent-devbox mcp: {}", err.message));
            return err.exit_code();
        }
    };
    let adapter = Arc::new(Adapter::new(client, cfg));
    serve(
        tokio::io::stdin(),
        tokio::io::stdout(),
        adapter,
        shutdown_signal(),
    )
    .await;
    ExitCode::Ok
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => ctrl_c.await,
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}

// ---------------------------------------------------------------------------------------
// JSON-RPC loop
// ---------------------------------------------------------------------------------------

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

type InFlight = Arc<Mutex<HashMap<String, Cancel>>>;

/// Serves MCP on `reader`/`writer` until EOF or `shutdown`, then closes every session.
pub async fn serve<R, W, S>(reader: R, writer: W, adapter: Arc<Adapter>, shutdown: S)
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
    S: Future<Output = ()>,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(msg) = out_rx.recv().await {
            let mut line = serde_json::to_vec(&msg).unwrap_or_default();
            line.push(b'\n');
            if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });

    let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    let mut buf = Vec::new();
    tokio::pin!(shutdown);
    loop {
        // Only `shutdown` can interrupt a read, and then the partial line is not needed.
        let read = tokio::select! {
            _ = &mut shutdown => break,
            read = read_bounded_line(&mut reader, &mut buf, MAX_MESSAGE_LINE) => read,
        };
        match read {
            Ok(LineRead::Line) => {
                if buf.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let msg = match serde_json::from_slice::<Value>(&buf) {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = out_tx.send(rpc_error(&Value::Null, -32700, "parse error"));
                        continue;
                    }
                };
                if let Some(task) = handle_message(&adapter, msg, &out_tx, &in_flight) {
                    tasks.retain(|t| !t.is_finished());
                    tasks.push(task);
                }
            }
            Ok(LineRead::TooLong) => {
                let _ = out_tx.send(rpc_error(&Value::Null, -32700, "message too large"));
            }
            Ok(LineRead::Eof) | Err(_) => break,
        }
    }

    // Nobody will read the answers: stop running commands and let calls end briefly.
    for cancel in lock(&in_flight).values() {
        cancel.cancel();
    }
    let grace = adapter.cfg.shutdown_grace;
    let _ = tokio::time::timeout(grace, async {
        for task in &mut tasks {
            let _ = task.await;
        }
    })
    .await;
    for task in &tasks {
        task.abort();
    }
    adapter.shutdown().await;
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn handle_message(
    adapter: &Arc<Adapter>,
    msg: Value,
    out: &mpsc::UnboundedSender<Value>,
    in_flight: &InFlight,
) -> Option<JoinHandle<()>> {
    let Value::Object(obj) = msg else {
        let _ = out.send(rpc_error(
            &Value::Null,
            -32600,
            "invalid request (batches are not supported)",
        ));
        return None;
    };
    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // A response to a request this server never sends, or garbage.
        if id.is_some() && !obj.contains_key("result") && !obj.contains_key("error") {
            let _ = out.send(rpc_error(
                &id.unwrap_or(Value::Null),
                -32600,
                "invalid request",
            ));
        }
        return None;
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        if let Some(id) = &id {
            let _ = out.send(rpc_error(
                id,
                -32600,
                "invalid request: jsonrpc must be \"2.0\"",
            ));
        }
        return None;
    }
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    let Some(id) = id else {
        if method == "notifications/cancelled" {
            if let Some(target) = params.get("requestId") {
                if let Some(cancel) = lock(in_flight).get(&target.to_string()) {
                    cancel.cancel();
                }
            }
        }
        // `notifications/initialized` and any other notification need no answer.
        return None;
    };
    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let version = SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|v| **v == requested)
                .unwrap_or(&SUPPORTED_PROTOCOL_VERSIONS[0]);
            let _ = out.send(rpc_result(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "agent-devbox", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                }),
            ));
            None
        }
        "ping" => {
            let _ = out.send(rpc_result(&id, json!({})));
            None
        }
        "tools/list" => {
            let tools: Vec<Value> = tool_specs().iter().map(ToolSpec::to_json).collect();
            let _ = out.send(rpc_result(&id, json!({ "tools": tools })));
            None
        }
        "tools/call" => {
            let Some(name) = params
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                let _ = out.send(rpc_error(&id, -32602, "tools/call needs a tool `name`"));
                return None;
            };
            if !tool_specs().iter().any(|t| t.name == name) {
                let _ = out.send(rpc_error(&id, -32602, &format!("unknown tool `{name}`")));
                return None;
            }
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let chat = ChatKey::from_meta(params.get("_meta"));
            let key = id.to_string();
            let cancel = Cancel::new();
            lock(in_flight).insert(key.clone(), cancel.clone());
            let adapter = adapter.clone();
            let out = out.clone();
            let in_flight = in_flight.clone();
            Some(tokio::spawn(async move {
                let result = match chat {
                    Ok(chat) => adapter.call_tool(&chat, &name, args, &cancel).await,
                    Err(err) => CallResult::error(&err),
                };
                lock(&in_flight).remove(&key);
                // The client asked to stop and expects no answer for this request.
                if !cancel.is_cancelled() {
                    let _ = out.send(rpc_result(&id, result.to_json()));
                }
            }))
        }
        _ => {
            let _ = out.send(rpc_error(
                &id,
                -32601,
                &format!("method not found: {method}"),
            ));
            None
        }
    }
}

// ---------------------------------------------------------------------------------------
// Tool results
// ---------------------------------------------------------------------------------------

pub struct CallResult {
    content: Vec<Value>,
    is_error: bool,
}

impl CallResult {
    fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![text_item(text.into())],
            is_error: false,
        }
    }

    fn json(value: &Value) -> Self {
        Self::text(serde_json::to_string(value).unwrap_or_default())
    }

    fn error(err: &ToolError) -> Self {
        let mut text = format!("error ({}): {}", err.reason, err.message);
        if let Some(hint) = &err.hint {
            text.push_str(&format!("\nhint: {hint}"));
        }
        Self {
            content: vec![text_item(text)],
            is_error: true,
        }
    }

    /// Replaces writer session IDs in text items. Tools never put one there; this keeps a
    /// mistake (or a helper's error text) from showing one to the model.
    fn redact(mut self, ids: &[String]) -> Self {
        for item in &mut self.content {
            if let Some(Value::String(text)) = item.get_mut("text") {
                for id in ids.iter().filter(|id| id.len() >= 8) {
                    if text.contains(id.as_str()) {
                        *text = text.replace(id.as_str(), "[REDACTED]");
                    }
                }
            }
        }
        self
    }

    fn to_json(&self) -> Value {
        json!({ "content": self.content, "isError": self.is_error })
    }
}

/// One text content item, cut to `MAX_TOOL_TEXT_BYTES` with a note when longer.
fn text_item(text: String) -> Value {
    json!({ "type": "text", "text": bound_text(text) })
}

/// True when `v` fits a tool result's text bound with room to spare.
fn fits_tool(v: &Value) -> bool {
    serde_json::to_string(v).is_ok_and(|t| t.len() + 256 <= MAX_TOOL_TEXT_BYTES)
}

pub fn bound_text(mut text: String) -> String {
    if text.len() <= MAX_TOOL_TEXT_BYTES {
        return text;
    }
    let total = text.len();
    let note = format!(
        "\n[truncated: showing the first part of {total} bytes. Ask for less: a smaller line range, a narrower path or glob.]"
    );
    let mut cut = MAX_TOOL_TEXT_BYTES - note.len();
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push_str(&note);
    text
}

fn fail(reason: &str, message: impl Into<String>) -> ToolError {
    ToolError {
        reason: reason.into(),
        message: message.into(),
        hint: None,
    }
}

fn from_cli(err: CliError) -> ToolError {
    let reason = cli_reason(&err);
    let message = if reason == reasons::AMBIGUOUS_NAME {
        crate::explain::with_candidates(err.message, err.details.as_ref())
    } else {
        err.message
    };
    ToolError {
        reason,
        message,
        hint: err.hint,
    }
}

type ToolOutcome = Result<CallResult, ToolError>;

// ---------------------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------------------

struct Args(Map<String, Value>);

impl Args {
    fn new(value: Value) -> Result<Self, ToolError> {
        match value {
            Value::Object(map) => Ok(Self(map)),
            Value::Null => Ok(Self(Map::new())),
            _ => Err(fail("invalid_input", "arguments must be an object")),
        }
    }

    fn opt_str(&self, key: &str) -> Result<Option<String>, ToolError> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(fail("invalid_input", format!("`{key}` must be a string"))),
        }
    }

    fn str(&self, key: &str) -> Result<String, ToolError> {
        self.opt_str(key)?
            .ok_or_else(|| fail("invalid_input", format!("`{key}` is required")))
    }

    fn opt_u32(&self, key: &str) -> Result<Option<u32>, ToolError> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .map(Some)
                .ok_or_else(|| {
                    fail(
                        "invalid_input",
                        format!("`{key}` must be a non-negative integer"),
                    )
                }),
        }
    }

    fn u32(&self, key: &str) -> Result<u32, ToolError> {
        self.opt_u32(key)?
            .ok_or_else(|| fail("invalid_input", format!("`{key}` is required")))
    }

    fn opt_bool(&self, key: &str) -> Result<bool, ToolError> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(fail(
                "invalid_input",
                format!("`{key}` must be true or false"),
            )),
        }
    }

    fn str_list(&self, key: &str) -> Result<Vec<String>, ToolError> {
        let items = match self.0.get(key) {
            Some(Value::Array(items)) if !items.is_empty() => items,
            _ => {
                return Err(fail(
                    "invalid_input",
                    format!("`{key}` must be a non-empty list of names"),
                ))
            }
        };
        items
            .iter()
            .map(|v| match v.as_str() {
                Some(s) if !s.trim().is_empty() && !s.chars().any(char::is_control) => {
                    Ok(s.to_string())
                }
                _ => Err(fail(
                    "invalid_input",
                    format!("every `{key}` entry must be a name"),
                )),
            })
            .collect()
    }

    fn app(&self) -> Result<String, ToolError> {
        let app = self.str("app")?;
        validate_app_ref(&app).map_err(from_cli)?;
        Ok(app)
    }

    fn request_id(&self) -> Result<String, ToolError> {
        request_id_or_new(self.opt_str("request_id")?).map_err(from_cli)
    }

    fn project_path(&self, key: &str, allow_root: bool) -> Result<String, ToolError> {
        let path = self.opt_str(key)?.unwrap_or_default();
        if (path.is_empty() && allow_root) || is_valid_project_path(&path) {
            Ok(path)
        } else {
            Err(ToolError {
                reason: reasons::PATH_OUTSIDE_PROJECT.into(),
                message: format!("`{path}` is not a path inside the project"),
                hint: Some(
                    "Use a relative path with forward slashes, such as `frontend/src/App.tsx`."
                        .into(),
                ),
            })
        }
    }
}

// ---------------------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------------------

/// `_meta` keys that name the calling chat, most specific first.
const CHAT_META_KEYS: &[&str] = &["ai.opencode/sessionID", "sessionId", "session_id"];
/// Longer chat IDs are refused rather than shortened, so two chats can never share a key.
const MAX_CHAT_ID_BYTES: usize = 512;

/// Which chat a `tools/call` comes from. Calls without a chat ID in `params._meta` share one
/// process-wide default chat, which no client-supplied ID can collide with. Client IDs are
/// kept only as a SHA-256 digest: they are opaque, may be sensitive, and must not reach a
/// path or a log line.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ChatKey {
    Default,
    Client([u8; 32]),
}

impl std::fmt::Debug for ChatKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatKey::Default => f.write_str("ChatKey::Default"),
            ChatKey::Client(_) => f.write_str("ChatKey::Client(..)"),
        }
    }
}

impl ChatKey {
    /// The first non-empty string under one of [`CHAT_META_KEYS`], else the default chat.
    pub fn from_meta(meta: Option<&Value>) -> Result<Self, ToolError> {
        let Some(meta) = meta.and_then(Value::as_object) else {
            return Ok(ChatKey::Default);
        };
        let Some(id) = CHAT_META_KEYS
            .iter()
            .filter_map(|k| meta.get(*k).and_then(Value::as_str))
            .find(|id| !id.is_empty())
        else {
            return Ok(ChatKey::Default);
        };
        if id.len() > MAX_CHAT_ID_BYTES {
            return Err(fail(
                "invalid_input",
                format!(
                    "the chat ID in `_meta` is longer than {MAX_CHAT_ID_BYTES} bytes; this server cannot tell chats apart with it"
                ),
            ));
        }
        Ok(ChatKey::Client(Sha256::digest(id.as_bytes()).into()))
    }
}

/// What one chat owns for one app: the writer session and the SSH child behind it (whose
/// forward is the chat's preview port).
struct OpenApp {
    chat: ChatKey,
    app_id: String,
    slug: String,
    session: WorkspaceSession,
}

type OpenKey = (ChatKey, String);

/// Holds the API client and one workspace session per (chat, app) pair.
pub struct Adapter {
    client: ApiClient,
    cfg: McpConfig,
    open: tokio::sync::Mutex<HashMap<OpenKey, Arc<OpenApp>>>,
    /// Chats whose session another chat in this process took over, so their next call says
    /// so instead of looking as if the app had never been opened.
    replaced: Mutex<HashSet<OpenKey>>,
    /// Slug or ID to app ID, learned from API answers. Not chat-owned: it grants nothing.
    aliases: Mutex<HashMap<String, String>>,
    /// Serializes `app_open` so two calls cannot start two sessions for one app.
    open_lock: tokio::sync::Mutex<()>,
}

impl Adapter {
    pub fn new(client: ApiClient, cfg: McpConfig) -> Self {
        Self {
            client,
            cfg,
            open: tokio::sync::Mutex::new(HashMap::new()),
            replaced: Mutex::new(HashSet::new()),
            aliases: Mutex::new(HashMap::new()),
            open_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Closes every chat's sessions (SSH children exit, preview forwards close).
    pub async fn shutdown(&self) {
        let apps: Vec<Arc<OpenApp>> = self.open.lock().await.drain().map(|(_, a)| a).collect();
        futures_util::future::join_all(apps.iter().map(|a| a.session.close())).await;
    }

    /// PID of the default chat's SSH child for an open app, for diagnostics and tests.
    pub async fn session_pid(&self, app: &str) -> Option<u32> {
        self.session_pid_in(&ChatKey::Default, app).await
    }

    /// PID of one chat's SSH child for an open app, for diagnostics and tests.
    pub async fn session_pid_in(&self, chat: &ChatKey, app: &str) -> Option<u32> {
        let open = self.find_open(chat, app).await?;
        open.session.child_pid()
    }

    fn remember(&self, app: &AppSummary) {
        let mut aliases = lock(&self.aliases);
        aliases.insert(app.id.clone(), app.id.clone());
        aliases.insert(app.slug.clone(), app.id.clone());
    }

    async fn find_open(&self, chat: &ChatKey, app: &str) -> Option<Arc<OpenApp>> {
        let id = lock(&self.aliases).get(app).cloned()?;
        self.open.lock().await.get(&(chat.clone(), id)).cloned()
    }

    async fn require_open(&self, chat: &ChatKey, app: &str) -> Result<Arc<OpenApp>, ToolError> {
        if let Some(open) = self.find_open(chat, app).await {
            return Ok(open);
        }
        let id = lock(&self.aliases).get(app).cloned();
        if let Some(id) = id {
            if lock(&self.replaced).contains(&(chat.clone(), id)) {
                return Err(ToolError {
                    reason: reasons::WRITER_SESSION_REPLACED.into(),
                    message: format!(
                        "another chat took over `{app}`, so this chat can no longer change it"
                    ),
                    hint: Some(
                        "Ask the person before calling app_open with take_over true; it disconnects the other chat."
                            .into(),
                    ),
                });
            }
        }
        Err(ToolError {
            reason: "app_not_open".into(),
            message: format!("`{app}` is not open in this chat"),
            hint: Some(format!(
                "Call app_open with app \"{app}\" first. Tools never open an app implicitly."
            )),
        })
    }

    /// The server gives an app one writer session at a time, so once `chat` holds it any other
    /// chat's session for the app is dead: close its SSH child so it cannot reconnect.
    async fn evict_other_chats(&self, chat: &ChatKey, app_id: &str) {
        let evicted: Vec<Arc<OpenApp>> = {
            let mut open = self.open.lock().await;
            let keys: Vec<OpenKey> = open
                .keys()
                .filter(|(c, id)| id == app_id && c != chat)
                .cloned()
                .collect();
            keys.iter().filter_map(|k| open.remove(k)).collect()
        };
        {
            let mut replaced = lock(&self.replaced);
            for e in &evicted {
                replaced.insert((e.chat.clone(), e.app_id.clone()));
            }
        }
        futures_util::future::join_all(evicted.iter().map(|e| e.session.close())).await;
    }

    pub async fn call_tool(
        &self,
        chat: &ChatKey,
        name: &str,
        args: Value,
        cancel: &Cancel,
    ) -> CallResult {
        let app = args.get("app").and_then(Value::as_str).map(str::to_string);
        // Before as well as after: a call may close a session (app_stop, a take-over).
        let mut ids = self.session_ids().await;
        let outcome = match Args::new(args) {
            Ok(args) => self.dispatch(chat, name, &args, cancel).await,
            Err(e) => Err(e),
        };
        ids.extend(self.session_ids().await);
        let result = match outcome {
            Ok(result) => result,
            Err(err) => CallResult::error(&explain_tool(err, app.as_deref())),
        };
        result.redact(&ids)
    }

    async fn session_ids(&self) -> Vec<String> {
        self.open
            .lock()
            .await
            .values()
            .map(|o| o.session.editor_session())
            .collect()
    }

    async fn dispatch(&self, chat: &ChatKey, name: &str, a: &Args, cancel: &Cancel) -> ToolOutcome {
        match name {
            "app_list" => {
                let list = self
                    .client
                    .app_list(a.opt_str("query")?.as_deref())
                    .await
                    .map_err(from_cli)?;
                for app in &list.apps {
                    self.remember(app);
                }
                Ok(CallResult::json(&json!(list)))
            }
            "app_create" => self.app_create(a).await,
            "env_list" => self.env_list(a).await,
            "env_check" => {
                let env = a.str("env")?;
                parse_env_id(&env).map_err(from_cli)?;
                let resp = self.client.env_check(&env).await.map_err(from_cli)?;
                let mut v = json!(resp);
                v["request_instructions"] = json!(shorten(&resp.request_instructions, 2000));
                v["next"] = json!(if resp.allowed {
                    format!("Use env \"{}\" in app_create.", resp.env_id)
                } else {
                    "The person is missing a group this environment requires. Give them request_url and the instructions; app_create with this environment fails until they have access.".into()
                });
                Ok(CallResult::json(&v))
            }
            "release_history" => self.release_history(a).await,
            "app_status" => {
                let status = self.client.app_status(&a.app()?).await.map_err(from_cli)?;
                self.remember(&status.app);
                Ok(CallResult::json(&json!(status)))
            }
            "app_open" => self.app_open(chat, a).await,
            "app_history" => {
                let history = self
                    .client
                    .app_history(&a.app()?, a.opt_u32("limit")?)
                    .await
                    .map_err(from_cli)?;
                Ok(CallResult::json(&json!(history)))
            }
            "app_restore" => {
                let app = a.app()?;
                let commit = a.str("commit")?;
                validate_commit(&commit).map_err(from_cli)?;
                let req = AppRestoreRequest {
                    request_id: a.request_id()?,
                    commit,
                };
                let resp = self
                    .client
                    .app_restore(&app, &req)
                    .await
                    .map_err(from_cli)?;
                let mut v = with_request_id(&req.request_id, json!(resp));
                if resp.workspace_sync_required {
                    v["next"] = json!(
                        "The open workspace still shows the old files. Call sync to bring them in (ask first if there is unsaved work)."
                    );
                }
                Ok(CallResult::json(&v))
            }
            "deploy_dev" => {
                let app = a.app()?;
                let commit = a.opt_str("commit")?;
                if let Some(c) = &commit {
                    validate_commit(c).map_err(from_cli)?;
                }
                let req = ReleaseCreateRequest {
                    request_id: a.request_id()?,
                    commit,
                };
                let resp = self
                    .client
                    .release_create(&app, &req)
                    .await
                    .map_err(from_cli)?;
                let mut v = with_request_id(&req.request_id, resp);
                v["next"] = json!("The build takes a few minutes. Poll deploy_status; when the review address is serving, give it to the person to try.");
                Ok(CallResult::json(&v))
            }
            "deploy_status" => {
                let app = a.app()?;
                let view = match a.opt_u32("release")? {
                    Some(n) => self.client.release_show(&app, n).await.map_err(from_cli)?,
                    None => self
                        .client
                        .release_list(&app)
                        .await
                        .map_err(from_cli)?
                        .releases
                        .into_iter()
                        .max_by_key(|r| r.number)
                        .ok_or_else(|| ToolError {
                            reason: "not_found".into(),
                            message: format!("`{app}` has no releases yet"),
                            hint: Some("Save the work, then call deploy_dev.".into()),
                        })?,
                };
                Ok(CallResult::json(&json!(view)))
            }
            "release_request" => {
                let app = a.app()?;
                let number = a.u32("number")?;
                let req = ReleasePromoteRequest {
                    request_id: a.request_id()?,
                };
                let c = self
                    .client
                    .release_promote(&app, number, &req)
                    .await
                    .map_err(from_cli)?;
                Ok(confirmation_result(
                    &req.request_id,
                    &c,
                    &format!("Release {number} is not published yet."),
                ))
            }
            "release_rollback" => {
                let app = a.app()?;
                let req = RollbackRequest {
                    request_id: a.request_id()?,
                    to: a.opt_u32("to")?,
                };
                let c = self
                    .client
                    .release_rollback(&app, &req)
                    .await
                    .map_err(from_cli)?;
                Ok(confirmation_result(
                    &req.request_id,
                    &c,
                    "Production has not changed yet.",
                ))
            }
            "access_list" => {
                let list = self.client.access_list(&a.app()?).await.map_err(from_cli)?;
                Ok(CallResult::json(&json!(list)))
            }
            "access_check" => {
                let app = a.app()?;
                let principal = a.str("principal")?;
                let scope = scope_for(a.opt_u32("review")?);
                let resp = self
                    .client
                    .access_check(&app, &principal, scope)
                    .await
                    .map_err(from_cli)?;
                Ok(CallResult::json(&json!(resp)))
            }
            "access_grant" | "access_revoke" => {
                let app = a.app()?;
                let principals = a.str_list("principals")?;
                let grant = name == "access_grant";
                let req = AccessChangeRequest {
                    request_id: a.request_id()?,
                    scope: scope_for(a.opt_u32("review")?),
                    add: if grant {
                        principals.clone()
                    } else {
                        Vec::new()
                    },
                    remove: if grant { Vec::new() } else { principals },
                };
                let resp = self
                    .client
                    .access_change(&app, &req)
                    .await
                    .map_err(from_cli)?;
                let mut v = with_request_id(&req.request_id, json!(resp));
                if let Some(pending) = &resp.pending {
                    v["next"] = json!(confirmation_sentence(
                        pending,
                        "Nobody new can open the app yet."
                    ));
                }
                Ok(CallResult::json(&v))
            }
            "confirmation_status" => {
                let id = a.str("id")?;
                let view = self.client.confirmation(&id).await.map_err(from_cli)?;
                Ok(CallResult::json(&json!(view)))
            }
            _ => self.workspace_tool(chat, name, a, cancel).await,
        }
    }

    async fn env_list(&self, a: &Args) -> ToolOutcome {
        let query = a.opt_str("query")?.map(|q| q.to_lowercase());
        let list = self.client.env_list().await.map_err(from_cli)?;
        let matches = |e: &&agent_devbox_protocol::EnvSummary| match &query {
            None => true,
            Some(q) => {
                [&e.id, &e.name, &e.description]
                    .iter()
                    .any(|f| f.to_lowercase().contains(q))
                    || e.packages.iter().any(|p| p.to_lowercase().contains(q))
            }
        };
        let envs: Vec<&agent_devbox_protocol::EnvSummary> =
            list.envs.iter().filter(matches).collect();
        let full = envs
            .iter()
            .map(|e| {
                json!({
                    "id": e.id,
                    "name": e.name,
                    "description": shorten(&e.description, 300),
                    "data_tier": e.data_tier,
                    "data_classification": e.data_classification,
                    "packages": e.packages.iter().take(20).collect::<Vec<_>>(),
                })
            })
            .collect();
        let compact = envs
            .iter()
            .map(|e| json!({ "id": e.id, "name": e.name }))
            .collect();
        let next = match (envs.is_empty(), query.is_some()) {
            (true, true) => "No environment matches. Call env_list without query to see all of them.",
            (true, false) => "No environment is available to this person, so no app can be created yet. They need to ask their team for access to one.",
            _ => "Ask the person which environment the app belongs in (usually their team's), call env_check with its id, then pass it as `env` to app_create. Never guess one.",
        };
        let mut base = Map::new();
        base.insert("count".into(), json!(envs.len()));
        base.insert("next".into(), json!(next));
        Ok(CallResult::json(&fit_list(
            &base,
            "envs",
            full,
            compact,
            &[],
            fits_tool,
        )))
    }

    async fn release_history(&self, a: &Args) -> ToolOutcome {
        let app = a.app()?;
        let mut releases = self
            .client
            .release_list(&app)
            .await
            .map_err(from_cli)?
            .releases;
        releases.sort_by_key(|r| std::cmp::Reverse(r.number));
        let target = |t: &agent_devbox_protocol::TargetState| json!({ "requested": t.requested, "observed": t.observed, "url": t.url });
        let full = releases
            .iter()
            .map(|r| {
                json!({
                    "number": r.number,
                    "build": r.build,
                    "build_message": r.build_message.as_deref().map(|m| shorten(m, 200)),
                    "source_commit": r.source_commit,
                    "created_by_upn": r.created_by_upn,
                    "created_at": r.created_at,
                    "owner_confirmed_at": r.owner_confirmed_at,
                    "review": target(&r.dev),
                    "production": target(&r.prod),
                })
            })
            .collect();
        let compact = releases
            .iter()
            .map(|r| json!({ "number": r.number, "build": r.build, "production": r.prod.observed }))
            .collect();
        let mut base = Map::new();
        base.insert("app".into(), json!(app));
        base.insert("count".into(), json!(releases.len()));
        base.insert(
            "next".into(),
            json!(if releases.is_empty() {
                "No releases yet. Save the work, then call deploy_dev."
            } else {
                "Newest first. deploy_status with `release` shows one in full."
            }),
        );
        Ok(CallResult::json(&fit_list(
            &base,
            "releases",
            full,
            compact,
            &[],
            fits_tool,
        )))
    }

    async fn app_create(&self, a: &Args) -> ToolOutcome {
        let name = a.str("name")?;
        let purpose = a.str("purpose")?;
        let env = a.str("env")?;
        if name.trim().is_empty() || purpose.trim().is_empty() {
            return Err(fail(
                "invalid_input",
                "`name` and `purpose` must not be empty",
            ));
        }
        parse_env_id(&env).map_err(from_cli)?;
        let slug = a.opt_str("slug")?;
        if let Some(s) = &slug {
            if !is_valid_slug(s) {
                return Err(fail(
                    "invalid_input",
                    format!("`{s}` is not a valid slug (lowercase letters, digits and `-`)"),
                ));
            }
        }
        let req = AppCreateRequest {
            request_id: a.request_id()?,
            name,
            purpose,
            env_id: env,
            template: a.opt_str("template")?,
            slug,
        };
        let resp = self.client.app_create(&req).await.map_err(from_cli)?;
        self.remember(&resp.app);
        let mut v = with_request_id(&req.request_id, json!(resp));
        v["next"] = json!(format!(
            "Call app_open with app \"{}\" to start editing.",
            resp.app.slug
        ));
        Ok(CallResult::json(&v))
    }

    async fn app_open(&self, chat: &ChatKey, a: &Args) -> ToolOutcome {
        let app = a.app()?;
        let take_over = a.opt_bool("take_over")?;
        let _guard = self.open_lock.lock().await;
        // Only this chat's own session is renewed; another chat's never leaves its entry.
        let existing = self.find_open(chat, &app).await;
        let req = AppOpenRequest {
            session_id: existing.as_ref().map(|o| o.session.editor_session()),
            take_over,
        };
        let opened = open_app(
            &self.client,
            &self.cfg.state_dir,
            &self.cfg.exe_path,
            &app,
            &req,
            self.cfg.workspace_wait,
        )
        .await
        .map_err(from_cli)?;
        self.remember(&opened.open.app);
        let app_id = opened.open.app.id.clone();
        self.evict_other_chats(chat, &app_id).await;
        lock(&self.replaced).remove(&(chat.clone(), app_id.clone()));
        let entry = match existing {
            Some(entry) => {
                entry
                    .session
                    .adopt_editor_session(
                        opened.open.editor_session.id.clone(),
                        opened.prep.host_alias.clone(),
                    )
                    .await;
                entry
            }
            None => {
                let session = start_session(
                    &self.client,
                    &self.cfg.state_dir,
                    &self.cfg.exe_path,
                    &opened,
                    self.cfg.ssh_program.clone(),
                    self.cfg.idle_timeout,
                    false,
                );
                let entry = Arc::new(OpenApp {
                    chat: chat.clone(),
                    app_id,
                    slug: opened.open.app.slug.clone(),
                    session,
                });
                self.open
                    .lock()
                    .await
                    .insert((chat.clone(), entry.app_id.clone()), entry.clone());
                entry
            }
        };
        // Connect now so a broken SSH setup shows up here rather than on the first edit.
        let hello = entry.session.connect().await?;
        let port = entry.session.local_port();
        Ok(CallResult::json(&json!({
            "app": {
                "id": opened.open.app.id,
                "slug": entry.slug,
                "name": opened.open.app.name,
            },
            "workspace": { "id": opened.open.workspace.id, "status": opened.open.workspace.status },
            "workspace_created": opened.open.workspace_created,
            "draft_commit": opened.open.draft_commit,
            "base_commit": hello.base_commit,
            // Holder and expiry only: the session ID never leaves the adapter.
            "writer_session": {
                "holder_upn": opened.open.editor_session.holder_upn,
                "expires_at": opened.open.editor_session.expires_at,
            },
            "preview_url_once_started": port.map(|p| format!("http://127.0.0.1:{p}/")),
            "next": "Call app_status for the project brief and next step, or list_files and read_file to start.",
        })))
    }

    async fn workspace_tool(
        &self,
        chat: &ChatKey,
        name: &str,
        a: &Args,
        cancel: &Cancel,
    ) -> ToolOutcome {
        let app = a.app()?;
        let open = self.require_open(chat, &app).await?;
        let session = &open.session;
        match name {
            "read_file" => {
                let op = ToolOp::Read {
                    path: a.project_path("path", false)?,
                    offset: a.opt_u32("offset")?,
                    limit: a.opt_u32("limit")?,
                };
                match session.request(op, Some(cancel)).await? {
                    ToolResult::File {
                        path,
                        content,
                        revision,
                        total_lines,
                        first_line,
                        truncated,
                    } => Ok(file_result(
                        path,
                        content,
                        revision,
                        total_lines,
                        first_line,
                        truncated,
                    )),
                    other => Err(unexpected(name, &other)),
                }
            }
            "write_file" => {
                let op = ToolOp::Write {
                    path: a.project_path("path", false)?,
                    content: a.str("content")?,
                    expected_revision: a.opt_str("expected_revision")?,
                };
                self.simple(session, op, cancel).await
            }
            "edit_file" => {
                let edits = match a.0.get("edits") {
                    Some(Value::Array(items)) if !items.is_empty() => items
                        .iter()
                        .map(|e| serde_json::from_value::<TextEdit>(e.clone()))
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| {
                            fail(
                                "invalid_input",
                                format!("each edit needs `old` and `new` strings: {e}"),
                            )
                        })?,
                    _ => {
                        return Err(fail(
                            "invalid_input",
                            "`edits` must be a non-empty list of {old, new} replacements",
                        ))
                    }
                };
                let op = ToolOp::Edit {
                    path: a.project_path("path", false)?,
                    expected_revision: a.str("expected_revision")?,
                    edits,
                };
                self.simple(session, op, cancel).await
            }
            "delete_file" => {
                let op = ToolOp::Delete {
                    path: a.project_path("path", false)?,
                    expected_revision: a.str("expected_revision")?,
                };
                self.simple(session, op, cancel).await
            }
            "list_files" => {
                let op = ToolOp::List {
                    path: a.project_path("path", true)?,
                    depth: a.opt_u32("depth")?,
                };
                self.simple(session, op, cancel).await
            }
            "search_files" => {
                let op = ToolOp::Search {
                    pattern: a.str("pattern")?,
                    glob: a.opt_str("glob")?,
                    max_results: a.opt_u32("max_results")?,
                };
                self.simple(session, op, cancel).await
            }
            "run_command" => {
                let cwd = match a.opt_str("cwd")? {
                    Some(_) => Some(a.project_path("cwd", true)?),
                    None => None,
                };
                let op = ToolOp::Run {
                    command: a.str("command")?,
                    cwd,
                    timeout_secs: a.opt_u32("timeout_secs")?,
                };
                self.simple(session, op, cancel).await
            }
            "preview" => {
                let action = match a.str("action")?.as_str() {
                    "start" => PreviewAction::Start,
                    "status" => PreviewAction::Status,
                    "stop" => PreviewAction::Stop,
                    other => {
                        return Err(fail(
                            "invalid_input",
                            format!("`action` must be start, status or stop, not `{other}`"),
                        ))
                    }
                };
                match session
                    .request(ToolOp::Preview { action }, Some(cancel))
                    .await?
                {
                    result @ ToolResult::Preview { running, .. } => {
                        let mut v = json!(result);
                        if running {
                            if let Some(port) = session.local_port() {
                                v["url"] = json!(format!("http://127.0.0.1:{port}/"));
                                v["note"] = json!("The person can open this URL in their browser on this computer while this chat is connected.");
                            }
                        }
                        Ok(CallResult::json(&v))
                    }
                    other => Err(unexpected(name, &other)),
                }
            }
            "screenshot" => {
                let op = ToolOp::Screenshot {
                    path: a.opt_str("path")?.unwrap_or_else(|| "/".into()),
                    width: a.opt_u32("width")?,
                    height: a.opt_u32("height")?,
                };
                match session.request(op, Some(cancel)).await? {
                    ToolResult::Screenshot {
                        mime,
                        data_b64,
                        width,
                        height,
                        page_errors,
                    } => screenshot_result(mime, data_b64, width, height, page_errors),
                    other => Err(unexpected(name, &other)),
                }
            }
            "check" => self.simple(session, ToolOp::Check, cancel).await,
            "save" => {
                let request_id = a.request_id()?;
                let op = ToolOp::Save {
                    request_id: request_id.clone(),
                    message: a.opt_str("message")?,
                };
                match session.request(op, Some(cancel)).await? {
                    ToolResult::Saved(saved) => {
                        let mut base = Map::new();
                        base.insert("request_id".into(), json!(request_id));
                        base.insert("next".into(), json!(match saved.status {
                            SaveStatus::SavedPartial => "Some files were refused and everything else was saved. Tell the person which files and why, fix or remove each one, then save again.",
                            SaveStatus::Saved | SaveStatus::Unchanged => "When the person wants to try it, call deploy_dev to build this version for review.",
                        }));
                        Ok(CallResult::json(&save_summary(&saved, base, fits_tool)))
                    }
                    ToolResult::Synced { commit, files } => Ok(CallResult::json(&json!({
                        "request_id": request_id,
                        "status": "synced",
                        "commit": commit,
                        "files": files,
                        "next": synced_instead_of_saved(&commit),
                    }))),
                    other => Err(unexpected(name, &other)),
                }
            }
            "sync" => {
                let op = ToolOp::Sync {
                    force: a.opt_bool("force")?,
                };
                self.simple(session, op, cancel).await
            }
            "workspace_status" => match session.request(ToolOp::Status, Some(cancel)).await? {
                result @ ToolResult::Status { .. } => Ok(CallResult::json(&status_result(result))),
                other => Err(unexpected(name, &other)),
            },
            "app_stop" => self.app_stop(&open, a).await,
            _ => Err(fail("invalid_input", format!("unknown tool `{name}`"))),
        }
    }

    async fn simple(&self, session: &WorkspaceSession, op: ToolOp, cancel: &Cancel) -> ToolOutcome {
        let result = session.request(op, Some(cancel)).await?;
        Ok(CallResult::json(&json!(result)))
    }

    /// Save, read the tree digest, stop through the API, then close the session. A failed save
    /// does not prevent the stop; the disk then keeps the unsaved work.
    async fn app_stop(&self, open: &Arc<OpenApp>, a: &Args) -> ToolOutcome {
        let request_id = crate::ids::new_request_id();
        let message = a
            .opt_str("message")?
            .unwrap_or_else(|| "Save before stopping".into());
        let save = open
            .session
            .request(
                ToolOp::Save {
                    request_id: request_id.clone(),
                    message: Some(message),
                },
                None,
            )
            .await;
        let (tree_digest, dirty) = match open.session.request(ToolOp::Status, None).await {
            Ok(ToolResult::Status {
                tree_digest, dirty, ..
            }) => (Some(tree_digest), dirty),
            _ => (None, true),
        };
        let stop = self
            .client
            .app_stop(&open.app_id, &PodStopRequest { tree_digest })
            .await
            .map_err(from_cli)?;
        open.session.close().await;
        self.open
            .lock()
            .await
            .remove(&(open.chat.clone(), open.app_id.clone()));
        let (saved, save_error) = match save {
            Ok(ToolResult::Saved(s)) => {
                let summary = save_summary(&s, Map::new(), |v| {
                    serde_json::to_string(v).is_ok_and(|t| t.len() + 4096 <= MAX_TOOL_TEXT_BYTES)
                });
                (Some(summary), None)
            }
            Ok(ToolResult::Synced { commit, files }) => {
                let note = synced_instead_of_saved(&commit);
                let summary =
                    json!({ "status": "synced", "commit": commit, "files": files, "note": note });
                (Some(summary), None)
            }
            Ok(other) => (None, Some(unexpected("save", &other))),
            Err(e) => (None, Some(e)),
        };
        let unsaved = save_error.is_some() || dirty;
        Ok(CallResult::json(&json!({
            "request_id": request_id,
            "saved": saved,
            "save_error": save_error,
            "unsaved_work": unsaved,
            "stop": stop,
            "next": if unsaved {
                "The workspace stopped but its disk holds unsaved work. It is kept; app_open later recovers it so it can be saved."
            } else {
                "Stopped. Everything is saved; app_open resumes later."
            },
        })))
    }
}

fn synced_instead_of_saved(commit: &str) -> String {
    format!(
        "Nothing to save: the workspace had no edits of its own, and the saved draft had moved on (another save, a restore or a rollback), so the workspace now holds draft {commit}. Read files again before changing them."
    )
}

/// The helper's status plus a plain next step; `behind` means the saved draft moved on.
fn status_result(result: ToolResult) -> Value {
    let mut v = json!(result);
    let ToolResult::Status {
        base_commit,
        dirty,
        behind,
        draft_commit,
        ..
    } = result
    else {
        return v;
    };
    let draft = draft_commit.as_deref().unwrap_or("a newer commit");
    v["next"] = json!(match (behind, dirty) {
        (true, false) => format!(
            "The saved draft moved on to {draft} since this workspace started from {base_commit}. Call sync to load it before editing."
        ),
        (true, true) => format!(
            "The saved draft moved on to {draft} since this workspace started from {base_commit}, and the workspace has unsaved edits. Ask the person which to keep: sync with force true loads the draft and discards the edits; saving now is refused with save_parent_mismatch."
        ),
        (false, true) => "The workspace has unsaved edits. Save with a plain message once they work.".to_string(),
        (false, false) => "The workspace matches the saved draft.".to_string(),
    });
    v
}

fn with_request_id(request_id: &str, value: Value) -> Value {
    match value {
        Value::Object(mut map) => {
            map.insert("request_id".into(), json!(request_id));
            Value::Object(map)
        }
        other => json!({ "request_id": request_id, "result": other }),
    }
}

fn scope_for(review: Option<u32>) -> AccessScope {
    match review {
        Some(release) => AccessScope::Review { release },
        None => AccessScope::Prod,
    }
}

fn confirmation_sentence(c: &ConfirmationRequired, lead: &str) -> String {
    let mut text = format!(
        "{lead} The owner must open {} in their browser and confirm it there; this tool cannot confirm on their behalf.",
        c.confirmation.url
    );
    for also in &c.also_required {
        text.push_str(&format!(
            " An approver (not the owner) must also confirm at {}.",
            also.url
        ));
    }
    text.push_str(" Check progress with confirmation_status.");
    text
}

fn confirmation_result(request_id: &str, c: &ConfirmationRequired, lead: &str) -> CallResult {
    let sentence = confirmation_sentence(c, lead);
    let mut v = with_request_id(request_id, json!(c));
    v["next"] = json!(sentence.clone());
    CallResult {
        content: vec![
            text_item(sentence),
            text_item(serde_json::to_string(&v).unwrap_or_default()),
        ],
        is_error: false,
    }
}

fn unexpected(tool: &str, result: &ToolResult) -> ToolError {
    let kind = json!(result)
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    fail(
        "internal",
        format!("the workspace answered {tool} with an unexpected `{kind}` result"),
    )
}

/// Keeps the JSON valid when a file is too long for one answer by shortening `content`.
fn file_result(
    path: String,
    content: String,
    revision: String,
    total_lines: u32,
    first_line: u32,
    truncated: bool,
) -> CallResult {
    let mut v = json!({
        "path": path,
        "revision": revision,
        "first_line": first_line,
        "total_lines": total_lines,
        "truncated": truncated,
        "content": "",
    });
    let overhead = serde_json::to_string(&v).unwrap_or_default().len() + 256;
    let budget = MAX_TOOL_TEXT_BYTES.saturating_sub(overhead);
    let escaped_len = serde_json::to_string(&content).unwrap_or_default().len();
    let mut content = content;
    if escaped_len > budget {
        // Escaping can grow text up to 6x; shrink until it fits.
        let mut cut = budget.min(content.len());
        loop {
            while !content.is_char_boundary(cut) {
                cut -= 1;
            }
            let candidate = &content[..cut];
            if serde_json::to_string(candidate).unwrap_or_default().len() <= budget || cut == 0 {
                break;
            }
            cut = cut * 3 / 4;
        }
        content.truncate(cut);
        v["truncated"] = json!(true);
        v["note"] = json!("Only the start of this range fits in one answer. Read again with a smaller `limit` or a later `offset`.");
    }
    v["content"] = json!(content);
    CallResult::json(&v)
}

fn screenshot_result(
    mime: String,
    data_b64: String,
    width: u32,
    height: u32,
    page_errors: Vec<String>,
) -> ToolOutcome {
    // Base64 of MAX_SCREENSHOT_BYTES, with padding.
    let max_b64 = MAX_SCREENSHOT_BYTES.div_ceil(3) * 4;
    if data_b64.len() > max_b64 {
        return Err(fail(
            "screenshot_too_large",
            "the screenshot is larger than the limit; try a smaller width and height",
        ));
    }
    let summary = if page_errors.is_empty() {
        format!("{width}x{height} screenshot; no console errors or failed requests")
    } else {
        format!(
            "{width}x{height} screenshot; page errors:\n{}",
            page_errors.join("\n")
        )
    };
    Ok(CallResult {
        content: vec![
            json!({ "type": "image", "data": data_b64, "mimeType": mime }),
            text_item(summary),
        ],
        is_error: false,
    })
}

// ---------------------------------------------------------------------------------------
// Tool catalog
// ---------------------------------------------------------------------------------------

pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    /// Needs an app opened with `app_open`. `app` is added to the schema and required.
    pub workspace: bool,
    properties: fn() -> Value,
    required: &'static [&'static str],
}

impl ToolSpec {
    pub fn to_json(&self) -> Value {
        let mut properties = match (self.properties)() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let mut required: Vec<&str> = self.required.to_vec();
        if self.workspace {
            properties.insert("app".into(), app_prop());
            if !required.contains(&"app") {
                required.insert(0, "app");
            }
        }
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            },
        })
    }
}

fn app_prop() -> Value {
    json!({ "type": "string", "description": "The app's slug or ID, as shown by app_list or app_status." })
}

fn request_id_prop() -> Value {
    json!({ "type": "string", "description": "Optional idempotency key. Reuse the request_id from an earlier result to retry the same change safely; leave it out for a new change." })
}

fn revision_prop() -> Value {
    json!({ "type": "string", "description": "The `revision` from your most recent read_file of this file." })
}

pub fn tool_specs() -> &'static [ToolSpec] {
    TOOLS
}

static TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "env_list",
        description: "List the environments this person can see: `sbu/name` IDs with names, descriptions, data tier and packages. app_create needs one as `env`; find the person's team's environment here and confirm it with env_check.",
        workspace: false,
        properties: || json!({ "query": { "type": "string", "description": "Optional text to match against IDs, names, descriptions and packages." } }),
        required: &[],
    },
    ToolSpec {
        name: "env_check",
        description: "Check whether this person may use an environment: the directory groups they have and lack, and where to request access when one is missing. Call it before app_create.",
        workspace: false,
        properties: || json!({ "env": { "type": "string", "description": "Environment ID `sbu/name` from env_list." } }),
        required: &["env"],
    },
    ToolSpec {
        name: "app_list",
        description: "List the managed apps this person can see, with their IDs, slugs, owners and live release. Use it when the person mentions an app by name and you need its slug, or to show what already exists before creating something new.",
        workspace: false,
        properties: || json!({ "query": { "type": "string", "description": "Optional text to match against app names and slugs." } }),
        required: &[],
    },
    ToolSpec {
        name: "app_create",
        description: "Create a new app from a template: a private repository with a saved starting draft. Ask the person for a short name and one sentence on what it is for, and pick their environment with env_list and env_check (never guess one). Creating is safe to retry: passing the same request_id returns the same app instead of a second one. Afterwards call app_open to start editing.",
        workspace: false,
        properties: || json!({
            "name": { "type": "string", "description": "Short display name, such as \"Milestone tracker\"." },
            "purpose": { "type": "string", "description": "One plain sentence on what the app is for." },
            "env": { "type": "string", "description": "Environment ID `sbu/name` from env_list, such as `fi/web-apps`." },
            "slug": { "type": "string", "description": "Optional URL name (lowercase letters, digits, `-`). Derived from the name when left out." },
            "template": { "type": "string", "description": "Optional template name. Leave it out for the default." },
            "request_id": request_id_prop(),
        }),
        required: &["name", "purpose", "env"],
    },
    ToolSpec {
        name: "app_status",
        description: "Everything needed to pick up an app without earlier conversation: the saved draft, the workspace and whether it holds unsaved work, the live and review releases, viewers, confirmations waiting on someone, the project brief, a one-sentence summary to tell the person, and the single most useful next step. Call it first whenever the person returns to an app.",
        workspace: false,
        properties: || json!({ "app": app_prop() }),
        required: &["app"],
    },
    ToolSpec {
        name: "app_open",
        description: "Start or resume editing an app from this chat: wakes its private workspace, takes the app's writer session and connects. Every file, command, preview, check and save tool needs this first. If another chat is editing the app it fails with writer_session_active; pass take_over true only after the person agrees, because it disconnects the other chat.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "take_over": { "type": "boolean", "description": "Take the app from another chat that is editing it. Ask the person first." },
        }),
        required: &["app"],
    },
    ToolSpec {
        name: "app_history",
        description: "List the saved checkpoints of the app's draft, newest first, with their messages, authors and the releases built from each. Use it to find a version to restore or to deploy.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Most checkpoints to return." },
        }),
        required: &["app"],
    },
    ToolSpec {
        name: "app_restore",
        description: "Make an earlier saved checkpoint the current draft again. Nothing is lost: this adds a new checkpoint with the old files. If the app is open, call sync afterwards so the workspace shows the restored files, and ask the person first if there is unsaved work.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "commit": { "type": "string", "description": "Commit ID of the checkpoint, from app_history." },
            "request_id": request_id_prop(),
        }),
        required: &["app", "commit"],
    },
    ToolSpec {
        name: "deploy_dev",
        description: "Build a saved version of the app (the latest saved draft unless `commit` is given) and serve it on a private review address that only the owner, and reviewers they add, can open. Unsaved workspace changes are not included, so save first. A build takes a few minutes; follow it with deploy_status.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "commit": { "type": "string", "description": "Optional saved commit to build instead of the latest draft." },
            "request_id": request_id_prop(),
        }),
        required: &["app"],
    },
    ToolSpec {
        name: "deploy_status",
        description: "Show a release (the newest unless `release` is given): build progress or failure, and the review and production addresses with their state.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "release": { "type": "integer", "minimum": 1, "description": "Release number." },
        }),
        required: &["app"],
    },
    ToolSpec {
        name: "release_history",
        description: "List the app's releases, newest first: build state, source commit, who made it, and its review and production state and addresses. Use deploy_status for one release in full.",
        workspace: false,
        properties: || json!({ "app": app_prop() }),
        required: &["app"],
    },
    ToolSpec {
        name: "release_request",
        description: "Ask to publish a built and reviewed release to production. This publishes nothing by itself: it returns a confirmation page the app owner must open in their browser and confirm. Give the person the link and tell them production changes only after they confirm there. You cannot confirm on their behalf.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "number": { "type": "integer", "minimum": 1, "description": "Release number to publish." },
            "request_id": request_id_prop(),
        }),
        required: &["app", "number"],
    },
    ToolSpec {
        name: "release_rollback",
        description: "Ask to return production to an earlier release (the previous healthy one unless `to` is given). Like release_request, nothing changes until the owner confirms on the returned page in their browser; give them the link.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "to": { "type": "integer", "minimum": 1, "description": "Release number to return to." },
            "request_id": request_id_prop(),
        }),
        required: &["app"],
    },
    ToolSpec {
        name: "access_list",
        description: "List who can open the app: the owner, production viewers and the reviewers of each review release, with expiry dates.",
        workspace: false,
        properties: || json!({ "app": app_prop() }),
        required: &["app"],
    },
    ToolSpec {
        name: "access_check",
        description: "Check whether one person or group can open the app, in production or in review release `review`, and why: owner, a direct grant, a group membership, or the reason they are denied.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "principal": { "type": "string", "description": "Email-style user name, account name or group name." },
            "review": { "type": "integer", "minimum": 1, "description": "Check this review release instead of production." },
        }),
        required: &["app", "principal"],
    },
    ToolSpec {
        name: "access_grant",
        description: "Let people or groups open the app: production by default, or one review release with `review` (named people only; review access expires with the review). Nobody is added until the owner confirms on the returned page in their browser, and a new production audience also needs an approver's confirmation. Give the person the link or links.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "principals": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "User or group names to add." },
            "review": { "type": "integer", "minimum": 1, "description": "Grant access to this review release instead of production." },
            "request_id": request_id_prop(),
        }),
        required: &["app", "principals"],
    },
    ToolSpec {
        name: "access_revoke",
        description: "Remove people or groups from the app at once (production by default, or review release `review`). No confirmation is needed. The result says if someone can still get in through a group.",
        workspace: false,
        properties: || json!({
            "app": app_prop(),
            "principals": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "User or group names to remove." },
            "review": { "type": "integer", "minimum": 1, "description": "Remove from this review release instead of production." },
            "request_id": request_id_prop(),
        }),
        required: &["app", "principals"],
    },
    ToolSpec {
        name: "confirmation_status",
        description: "Check whether a confirmation returned by release_request, release_rollback or access_grant is still pending, or was confirmed, rejected, superseded or has expired.",
        workspace: false,
        properties: || json!({ "id": { "type": "string", "description": "The confirmation ID." } }),
        required: &["id"],
    },
    ToolSpec {
        name: "read_file",
        description: "Read a text file in the app's project. Paths are relative to the project root, such as `frontend/src/App.tsx`. Returns the content and its `revision`: always read a file before changing it and pass that revision to write_file, edit_file or delete_file. Long files come in pages; use `offset` (first line, from 1) and `limit` (number of lines).",
        workspace: true,
        properties: || json!({
            "path": { "type": "string", "description": "File path relative to the project root." },
            "offset": { "type": "integer", "minimum": 1, "description": "First line to return (1-based)." },
            "limit": { "type": "integer", "minimum": 1, "description": "Most lines to return (default 400)." },
        }),
        required: &["path"],
    },
    ToolSpec {
        name: "write_file",
        description: "Create a file or replace a whole file. To replace an existing file, pass the `expected_revision` from your latest read_file; leave it out only for a file that must not exist yet. If the file changed since you read it, this fails with revision_mismatch and changes nothing: read it again and redo the change. Prefer edit_file for small changes.",
        workspace: true,
        properties: || json!({
            "path": { "type": "string", "description": "File path relative to the project root." },
            "content": { "type": "string", "description": "The complete new file content." },
            "expected_revision": revision_prop(),
        }),
        required: &["path", "content"],
    },
    ToolSpec {
        name: "edit_file",
        description: "Change part of a file by replacing exact text. Each edit's `old` must match the file exactly, including spaces and line breaks, and occur once unless `replace_all` is true. Pass the `expected_revision` from your latest read_file; on revision_mismatch read the file again and redo the edit.",
        workspace: true,
        properties: || json!({
            "path": { "type": "string", "description": "File path relative to the project root." },
            "expected_revision": revision_prop(),
            "edits": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "properties": {
                        "old": { "type": "string", "description": "Exact text to replace." },
                        "new": { "type": "string", "description": "Replacement text." },
                        "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of exactly one." },
                    },
                    "required": ["old", "new"],
                    "additionalProperties": false,
                },
            },
        }),
        required: &["path", "expected_revision", "edits"],
    },
    ToolSpec {
        name: "delete_file",
        description: "Delete one file from the project. Pass the `expected_revision` from your latest read_file of it.",
        workspace: true,
        properties: || json!({
            "path": { "type": "string", "description": "File path relative to the project root." },
            "expected_revision": revision_prop(),
        }),
        required: &["path", "expected_revision"],
    },
    ToolSpec {
        name: "list_files",
        description: "List files and folders in the project, optionally under `path` and down to `depth` levels. Generated folders such as node_modules are left out.",
        workspace: true,
        properties: || json!({
            "path": { "type": "string", "description": "Folder relative to the project root; empty for the root." },
            "depth": { "type": "integer", "minimum": 1, "description": "How many folder levels to include." },
        }),
        required: &[],
    },
    ToolSpec {
        name: "search_files",
        description: "Search file contents with a regular expression, optionally only in files matching `glob` (such as `**/*.tsx`). Returns matching lines with their paths and line numbers.",
        workspace: true,
        properties: || json!({
            "pattern": { "type": "string", "description": "Regular expression to search for." },
            "glob": { "type": "string", "description": "Optional file pattern to limit the search." },
            "max_results": { "type": "integer", "minimum": 1, "description": "Most matches to return." },
        }),
        required: &["pattern"],
    },
    ToolSpec {
        name: "run_command",
        description: "Run a shell command in the project inside the app's private Linux workspace, which has no internet access, such as `npm test` or `uv run pytest`. Returns the exit code and the end of the output. New packages cannot be installed: the dependency files are frozen. The command is stopped after `timeout_secs`.",
        workspace: true,
        properties: || json!({
            "command": { "type": "string", "description": "Shell command to run." },
            "cwd": { "type": "string", "description": "Folder relative to the project root to run it in." },
            "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 1800, "description": "Stop the command after this many seconds (default 120)." },
        }),
        required: &["command"],
    },
    ToolSpec {
        name: "preview",
        description: "Start, check or stop the app's live development preview. `start` runs the template's development server in the workspace; when it is running the result includes a `url` on this computer (http://127.0.0.1:<port>/) that the person can open in their browser while this chat is connected. Use `status` to check health and to see the server's log after an error.",
        workspace: true,
        properties: || json!({
            "action": { "type": "string", "enum": ["start", "status", "stop"], "description": "What to do with the preview." },
        }),
        required: &["action"],
    },
    ToolSpec {
        name: "screenshot",
        description: "Take a screenshot of the running preview (start it first) at `path`, default `/`. Returns the image and any browser console errors or failed requests, so you can check a change the way the person will see it.",
        workspace: true,
        properties: || json!({
            "path": { "type": "string", "description": "Page path on the preview, such as `/` or `/reports?team=ops`." },
            "width": { "type": "integer", "minimum": 200, "description": "Viewport width in pixels." },
            "height": { "type": "integer", "minimum": 200, "description": "Viewport height in pixels." },
        }),
        required: &[],
    },
    ToolSpec {
        name: "check",
        description: "Run the template's checks: type checking, tests and the frozen-dependency check. Run it before saving a version you mean to deploy, and fix failures first.",
        workspace: true,
        properties: || json!({}),
        required: &[],
    },
    ToolSpec {
        name: "save",
        description: "Save the current project files as a new checkpoint of the draft, with a short `message` saying in plain words what changed. Saving is the only way work leaves the workspace, and deploy_dev builds saved versions only. Some files may be refused (suspected secrets, generated output, very large or binary files): they are named in the result and everything else is saved. Changing a dependency file refuses the whole save.",
        workspace: true,
        properties: || json!({
            "message": { "type": "string", "description": "What changed, in plain words." },
            "request_id": request_id_prop(),
        }),
        required: &[],
    },
    ToolSpec {
        name: "sync",
        description: "Replace the workspace files with the saved draft, for example after app_restore. It is refused while there is unsaved work unless `force` is true, which throws that work away: ask the person before forcing.",
        workspace: true,
        properties: || json!({
            "force": { "type": "boolean", "description": "Discard unsaved work. Ask the person first." },
        }),
        required: &[],
    },
    ToolSpec {
        name: "workspace_status",
        description: "Show which saved commit the workspace started from, whether its files differ from the last save (with the changed paths), and whether the saved draft has moved on since (`behind`, with `draft_commit`), in which case sync loads it.",
        workspace: true,
        properties: || json!({}),
        required: &[],
    },
    ToolSpec {
        name: "app_stop",
        description: "Save the project and stop the app's workspace when the person is done for now. The saved draft and the live app are kept, and app_open resumes later. If the save fails the workspace still stops and its disk keeps the unsaved work.",
        workspace: true,
        properties: || json!({
            "message": { "type": "string", "description": "Message for the save made before stopping." },
        }),
        required: &[],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_tools_require_app_and_names_are_unique() {
        let mut names = std::collections::HashSet::new();
        for spec in tool_specs() {
            assert!(names.insert(spec.name), "duplicate {}", spec.name);
            let v = spec.to_json();
            let required: Vec<&str> = v["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r.as_str().unwrap())
                .collect();
            for r in &required {
                assert!(
                    v["inputSchema"]["properties"].get(r).is_some(),
                    "{} requires undeclared {r}",
                    spec.name
                );
            }
            if spec.workspace {
                assert!(required.contains(&"app"), "{}", spec.name);
            }
        }
    }

    #[test]
    fn long_text_is_bounded_on_a_char_boundary() {
        let text = "é".repeat(MAX_TOOL_TEXT_BYTES);
        let out = bound_text(text);
        assert!(out.len() <= MAX_TOOL_TEXT_BYTES);
        assert!(out.contains("[truncated"));
    }

    #[test]
    fn file_results_stay_valid_json_when_shortened() {
        let content = "\u{1}".repeat(MAX_TOOL_TEXT_BYTES);
        let r = file_result("a.txt".into(), content, "sha256:x".into(), 1, 1, false);
        let text = r.content[0]["text"].as_str().unwrap();
        assert!(text.len() <= MAX_TOOL_TEXT_BYTES);
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["truncated"], true);
    }
}
