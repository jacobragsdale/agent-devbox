//! Shared steps between `open`, the app verbs and the MCP adapter: wait for a workspace,
//! write the managed SSH files, open an app and keep its writer session.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_devbox_protocol::{
    AppOpenRequest, AppOpenResponse, ErrorCode, ToolError, WorkspaceRuntimeStatus, WorkspaceView,
};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

use crate::client::ApiClient;
use crate::config::parse_host_alias;
use crate::error::{CliError, CliResult};
use crate::ids::is_valid_editor_session_id;
use crate::session::{Renewed, Renewer, SessionConfig, WorkspaceSession};
use crate::ssh::{ensure_keypair, upsert_known_hosts, upsert_ssh_config, write_cert_atomic};

const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How long an app open waits for a stopped workspace to start.
pub const APP_START_WAIT: Duration = Duration::from_secs(180);

pub async fn wait_for_running(
    client: &ApiClient,
    ws_id: &str,
    max_wait: Duration,
) -> CliResult<WorkspaceView> {
    let deadline = Instant::now() + max_wait;
    loop {
        let ws = client.ws_show(ws_id).await?;
        match ws.status {
            WorkspaceRuntimeStatus::Running => return Ok(ws),
            WorkspaceRuntimeStatus::Failed => {
                return Err(CliError::with_hint(
                    ErrorCode::RuntimeError,
                    format!("workspace `{}` entered failed state", ws.name),
                    "Inspect workspace logs or recreate the workspace.",
                ));
            }
            WorkspaceRuntimeStatus::Pending
            | WorkspaceRuntimeStatus::Stopping
            | WorkspaceRuntimeStatus::Stopped => {
                if Instant::now() >= deadline {
                    return Err(CliError::with_hint(
                        ErrorCode::Timeout,
                        format!(
                            "timed out after {}s waiting for workspace `{}` to become running (last status: {:?})",
                            max_wait.as_secs(),
                            ws.name,
                            ws.status
                        ),
                        "Increase --timeout or poll with `agent-devbox ws show`.",
                    ));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(POLL_INTERVAL.min(remaining)).await;
            }
        }
    }
}

/// Managed SSH files for one workspace alias.
#[derive(Debug, Clone, Serialize)]
pub struct SshPrep {
    pub host_alias: String,
    pub ssh_config_path: PathBuf,
    pub known_hosts_path: PathBuf,
    pub cert_path: PathBuf,
}

/// Keypair, a fresh certificate, the pinned host key and the config stanza.
pub async fn prepare_ssh(
    client: &ApiClient,
    state_dir: &Path,
    ws: &WorkspaceView,
    exe_path: &Path,
    editor_session: Option<&str>,
) -> CliResult<SshPrep> {
    let host_alias = ws.host_alias.clone();
    parse_host_alias(&host_alias)?;
    let pub_key = ensure_keypair(state_dir)?;
    let cert = client
        .request_ssh_cert(&ws.id, &pub_key, editor_session)
        .await?;
    let cert_path = write_cert_atomic(state_dir, &host_alias, &cert.certificate)?;
    let known_hosts_path = upsert_known_hosts(state_dir, &host_alias, &cert.host_public_key)?;
    let ssh_config_path = upsert_ssh_config(state_dir, &host_alias, exe_path)?;
    Ok(SshPrep {
        host_alias,
        ssh_config_path,
        known_hosts_path,
        cert_path,
    })
}

pub fn current_exe() -> CliResult<PathBuf> {
    std::env::current_exe().map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to determine current executable path: {e}"),
        )
    })
}

/// An app whose workspace is running and whose SSH files are ready.
#[derive(Debug, Clone)]
pub struct OpenedApp {
    pub open: AppOpenResponse,
    pub prep: SshPrep,
}

/// `APP_OPEN` (taking or renewing the writer session), wait for the workspace, write SSH files.
pub async fn open_app(
    client: &ApiClient,
    state_dir: &Path,
    exe_path: &Path,
    app: &str,
    req: &AppOpenRequest,
    max_wait: Duration,
) -> CliResult<OpenedApp> {
    let mut open = client.app_open(app, req).await?;
    if !is_valid_editor_session_id(&open.editor_session.id) {
        return Err(CliError::new(
            ErrorCode::Internal,
            "server returned an invalid writer session ID",
        ));
    }
    if open.workspace.status != WorkspaceRuntimeStatus::Running {
        open.workspace = wait_for_running(client, &open.workspace.id, max_wait).await?;
    }
    let prep = prepare_ssh(
        client,
        state_dir,
        &open.workspace,
        exe_path,
        Some(&open.editor_session.id),
    )
    .await?;
    Ok(OpenedApp { open, prep })
}

/// `details.reason` when the server sent one, otherwise the error code.
pub fn cli_reason(err: &CliError) -> String {
    err.details
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(|r| r.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            serde_json::to_value(err.code)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "internal".into())
        })
}

pub fn cli_to_tool_error(err: CliError) -> ToolError {
    ToolError {
        reason: cli_reason(&err),
        message: err.message,
        hint: err.hint,
    }
}

/// Renews through `APP_OPEN` with the current session ID, never with `take_over`.
pub struct ApiRenewer {
    pub client: ApiClient,
    pub state_dir: PathBuf,
    pub exe_path: PathBuf,
    pub app_id: String,
    pub max_wait: Duration,
    /// Keep the renewed ID in the CLI session store (CLI verbs, not the MCP adapter).
    pub persist: bool,
}

impl Renewer for ApiRenewer {
    fn renew(&self, current_session: String) -> BoxFuture<'static, Result<Renewed, ToolError>> {
        let client = self.client.clone();
        let state_dir = self.state_dir.clone();
        let exe_path = self.exe_path.clone();
        let app_id = self.app_id.clone();
        let max_wait = self.max_wait;
        let persist = self.persist;
        Box::pin(async move {
            let req = AppOpenRequest {
                session_id: Some(current_session),
                take_over: false,
            };
            let opened = open_app(&client, &state_dir, &exe_path, &app_id, &req, max_wait)
                .await
                .map_err(cli_to_tool_error)?;
            if persist {
                let _ = store_cli_session(
                    &state_dir,
                    &opened.open.app.id,
                    &opened.open.app.slug,
                    &opened.open.editor_session.id,
                );
            }
            Ok(Renewed {
                session_id: opened.open.editor_session.id,
                host_alias: opened.prep.host_alias,
            })
        })
    }
}

/// Session settings for an opened app.
pub fn session_config(
    client: &ApiClient,
    prep: &SshPrep,
    ssh_program: std::ffi::OsString,
    idle: Option<Duration>,
) -> SessionConfig {
    let mut cfg = SessionConfig::new(
        ssh_program,
        prep.ssh_config_path.clone(),
        prep.host_alias.clone(),
    );
    // ProxyCommand and Match exec run `agent-devbox` without `--url`.
    cfg.env.push((
        "AGENT_DEVBOX_URL".into(),
        client.base_url().as_str().trim_end_matches('/').to_string(),
    ));
    cfg.secrets = client
        .secret_values()
        .into_iter()
        .map(str::to_string)
        .collect();
    cfg.idle_timeout = idle;
    cfg
}

/// Starts a session for an opened app (not yet connected).
pub fn start_session(
    client: &ApiClient,
    state_dir: &Path,
    exe_path: &Path,
    opened: &OpenedApp,
    ssh_program: std::ffi::OsString,
    idle: Option<Duration>,
    persist: bool,
) -> WorkspaceSession {
    let cfg = session_config(client, &opened.prep, ssh_program, idle);
    let renewer = ApiRenewer {
        client: client.clone(),
        state_dir: state_dir.to_path_buf(),
        exe_path: exe_path.to_path_buf(),
        app_id: opened.open.app.id.clone(),
        max_wait: APP_START_WAIT,
        persist,
    };
    WorkspaceSession::new(
        cfg,
        opened.open.editor_session.id.clone(),
        Arc::new(renewer),
    )
}

// ---------------------------------------------------------------------------------------
// The CLI's own writer session. Each terminal command is short-lived, so the ID is kept on
// disk (owner-only) and renewed by the next command. An MCP chat keeps its ID in memory:
// two chats are two writers.
// ---------------------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionStore {
    apps: BTreeMap<String, StoredSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSession {
    slug: String,
    session_id: String,
}

fn session_store_path(state_dir: &Path) -> PathBuf {
    state_dir.join("apps").join("sessions.json")
}

fn read_store(state_dir: &Path) -> SessionStore {
    std::fs::read(session_store_path(state_dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// The stored writer session for an app ID or slug.
pub fn load_cli_session(state_dir: &Path, app: &str) -> Option<String> {
    let store = read_store(state_dir);
    store
        .apps
        .iter()
        .find(|(id, s)| id.as_str() == app || s.slug == app)
        .map(|(_, s)| s.session_id.clone())
        .filter(|id| is_valid_editor_session_id(id))
}

pub fn store_cli_session(
    state_dir: &Path,
    app_id: &str,
    slug: &str,
    session_id: &str,
) -> CliResult<()> {
    let mut store = read_store(state_dir);
    store.apps.insert(
        app_id.to_string(),
        StoredSession {
            slug: slug.to_string(),
            session_id: session_id.to_string(),
        },
    );
    let bytes = serde_json::to_vec_pretty(&store)
        .map_err(|e| CliError::new(ErrorCode::Internal, format!("session store: {e}")))?;
    let path = session_store_path(state_dir);
    if let Some(parent) = path.parent() {
        crate::ssh::ensure_private_dir(parent)?;
    }
    crate::ssh::write_private_file_atomic(&path, &bytes)
}

#[test]
fn cli_session_store_finds_by_id_or_slug() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(load_cli_session(dir.path(), "tracker"), None);
    store_cli_session(dir.path(), "k3x9q2m7a1bc", "tracker", "es-1").unwrap();
    store_cli_session(dir.path(), "zzzzzzzzzzzz", "other", "es-2").unwrap();
    assert_eq!(
        load_cli_session(dir.path(), "tracker").as_deref(),
        Some("es-1")
    );
    assert_eq!(
        load_cli_session(dir.path(), "k3x9q2m7a1bc").as_deref(),
        Some("es-1")
    );
    store_cli_session(dir.path(), "k3x9q2m7a1bc", "tracker", "es-3").unwrap();
    assert_eq!(
        load_cli_session(dir.path(), "tracker").as_deref(),
        Some("es-3")
    );
}
