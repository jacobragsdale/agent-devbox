//! The project's dev server.
//!
//! It runs detached from the tool server, in its own process group with output to a log
//! in the state directory, so it outlives the SSH session that started it: the workspace
//! lease owns its lifetime. `preview.json` records it so a later tool server finds it.

use std::fs::{self, File};
use std::process::Stdio;
use std::time::Duration;

use agent_devbox_protocol::{PreviewAction, ToolError, ToolResult, PREVIEW_PORT};
use serde::{Deserialize, Serialize};

use crate::config::{self, PreviewConfig};
use crate::process::{is_running, proc_stat, shell_command, signal_group};
use crate::project::AppWorkspace;
use crate::util::{file_tail, internal, reason, tool_err, with_hint, write_atomic};

const RECORD_FILE: &str = "preview.json";
pub const LOG_FILE: &str = "preview.log";
const LOG_TAIL_BYTES: usize = 2 * 1024;
const STOP_GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PreviewRecord {
    /// Also the process group ID: the preview leads its own group.
    pid: u32,
    starttime: u64,
    port: u16,
    health_path: String,
}

impl PreviewRecord {
    /// The recorded process still exists, is not a zombie and is the same process.
    fn alive(&self) -> bool {
        is_running(self.pid)
            && proc_stat(self.pid)
                .is_some_and(|s| s.starttime == self.starttime && s.pgrp == self.pid)
    }
}

fn load_record(ws: &AppWorkspace) -> Option<PreviewRecord> {
    let raw = fs::read(ws.state_path(RECORD_FILE)).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn live_record(ws: &AppWorkspace) -> Option<PreviewRecord> {
    load_record(ws).filter(PreviewRecord::alive)
}

fn store_record(ws: &AppWorkspace, record: &PreviewRecord) -> Result<(), ToolError> {
    ws.ensure_state_dir()?;
    let raw = serde_json::to_vec(record).map_err(|e| internal("cannot encode preview state", e))?;
    write_atomic(&ws.state_path(RECORD_FILE), &raw, 0o600, true)
        .map_err(|e| internal("cannot record the preview", e))
}

fn clear_record(ws: &AppWorkspace) {
    let _ = fs::remove_file(ws.state_path(RECORD_FILE));
}

fn log_tail(ws: &AppWorkspace) -> String {
    file_tail(&ws.state_path(LOG_FILE), LOG_TAIL_BYTES)
}

/// True when `http://127.0.0.1:<port><path>` answers with a success or a redirect.
pub async fn healthy(port: u16, path: &str) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    match client
        .get(format!("http://127.0.0.1:{port}{path}"))
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success() || resp.status().is_redirection(),
        Err(_) => false,
    }
}

fn view(ws: &AppWorkspace, running: bool, healthy: bool, port: u16) -> ToolResult {
    ToolResult::Preview {
        running,
        healthy,
        port,
        log_tail: log_tail(ws),
    }
}

pub async fn handle(ws: &AppWorkspace, action: PreviewAction) -> Result<ToolResult, ToolError> {
    match action {
        PreviewAction::Start => start(ws).await,
        PreviewAction::Status => status(ws).await,
        PreviewAction::Stop => stop(ws).await,
    }
}

/// Port and health path of the running preview, else of the configured one.
pub(crate) fn target(ws: &AppWorkspace) -> (u16, String) {
    if let Some(record) = live_record(ws) {
        return (record.port, record.health_path);
    }
    let cfg = config::load(&ws.project_root).ok();
    match cfg.as_ref().and_then(|c| c.preview().ok().flatten()) {
        Some(p) => (p.port, p.health_path.clone()),
        None => (PREVIEW_PORT, "/".to_string()),
    }
}

async fn start(ws: &AppWorkspace) -> Result<ToolResult, ToolError> {
    let cfg = config::load(&ws.project_root)?;
    let Some(preview) = cfg.preview().map_err(config::invalid)?.cloned() else {
        return Err(with_hint(
            tool_err(
                reason::INVALID_INPUT,
                "devbox.toml has no [preview] section, so there is no preview command",
            ),
            "Add [preview] with command (and port if it is not 5173) to devbox.toml.",
        ));
    };
    if let Some(record) = live_record(ws) {
        if healthy(record.port, &record.health_path).await {
            return Ok(view(ws, true, true, record.port));
        }
        return wait_healthy(ws, &record).await;
    }
    if healthy(preview.port, &preview.health_path).await {
        // Something else already serves the port; starting another would fail to bind.
        return Ok(view(ws, false, true, preview.port));
    }
    let record = launch(ws, &preview)?;
    wait_healthy(ws, &record).await
}

fn launch(ws: &AppWorkspace, preview: &PreviewConfig) -> Result<PreviewRecord, ToolError> {
    ws.ensure_state_dir()?;
    let log = File::create(ws.state_path(LOG_FILE))
        .map_err(|e| internal("cannot create the preview log", e))?;
    let log_err = log
        .try_clone()
        .map_err(|e| internal("cannot create the preview log", e))?;
    let port = preview.port.to_string();
    let mut cmd = shell_command(&preview.command, &ws.project_root, &ws.child_env);
    cmd.env("PORT", &port)
        .env("ADB_PREVIEW_PORT", &port)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = tokio::process::Command::from(cmd)
        .spawn()
        .map_err(|e| internal("cannot start the preview command", e))?;
    let pid = child
        .id()
        .ok_or_else(|| tool_err(reason::INTERNAL, "the preview exited at once"))?;
    let starttime = proc_stat(pid).map(|s| s.starttime).unwrap_or_default();
    // Reap it if it exits while this tool server runs. Dropping the handle at exit leaves
    // the process running.
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    let record = PreviewRecord {
        pid,
        starttime,
        port: preview.port,
        health_path: preview.health_path.clone(),
    };
    store_record(ws, &record)?;
    Ok(record)
}

async fn wait_healthy(ws: &AppWorkspace, record: &PreviewRecord) -> Result<ToolResult, ToolError> {
    let deadline = tokio::time::Instant::now() + ws.preview_wait;
    let url = format!("http://127.0.0.1:{}{}", record.port, record.health_path);
    loop {
        if healthy(record.port, &record.health_path).await {
            return Ok(view(ws, true, true, record.port));
        }
        if !record.alive() {
            clear_record(ws);
            return Err(tool_err(
                reason::RUNTIME_ERROR,
                format!(
                    "the preview command exited before {url} answered. Log tail:\n{}",
                    log_tail(ws)
                ),
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(with_hint(
                tool_err(
                    reason::TIMEOUT,
                    format!(
                        "the preview is running but {url} did not answer within {} s. Log tail:\n{}",
                        ws.preview_wait.as_secs(),
                        log_tail(ws)
                    ),
                ),
                "Check the log tail and the port in devbox.toml, then stop and start the preview.",
            ));
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn status(ws: &AppWorkspace) -> Result<ToolResult, ToolError> {
    let record = live_record(ws);
    let (port, path) = target(ws);
    let healthy = healthy(port, &path).await;
    Ok(view(ws, record.is_some(), healthy, port))
}

async fn stop(ws: &AppWorkspace) -> Result<ToolResult, ToolError> {
    if let Some(record) = live_record(ws) {
        signal_group(record.pid, "TERM").await;
        let deadline = tokio::time::Instant::now() + STOP_GRACE;
        while record.alive() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Group members that ignored TERM go too, even when the leader has exited.
        signal_group(record.pid, "KILL").await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while record.alive() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    clear_record(ws);
    let (port, path) = target(ws);
    let healthy = healthy(port, &path).await;
    Ok(view(ws, false, healthy, port))
}
