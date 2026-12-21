//! Screenshots of the preview with headless Chromium, or with the project's own command.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use agent_devbox_protocol::{limits, ToolError, ToolResult};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use tokio::sync::watch;

use crate::config;
use crate::preview;
use crate::process::{run_bounded, shell_command, RunEnd, RunOptions};
use crate::project::AppWorkspace;
use crate::util::{internal, reason, tool_err, utf8_head, with_hint};

pub const DEFAULT_WIDTH: u32 = 1280;
pub const DEFAULT_HEIGHT: u32 = 800;
pub const MAX_WIDTH: u32 = 1600;
pub const MAX_HEIGHT: u32 = 1200;
const MIN_SIDE: u32 = 200;
const TIMEOUT: Duration = Duration::from_secs(60);
const SCALES: [f64; 3] = [1.0, 0.75, 0.5];
const MAX_PAGE_ERRORS: usize = 10;
const PAGE_ERROR_BYTES: usize = 300;
const BROWSER_NAMES: [&str; 4] = [
    "chromium",
    "chromium-browser",
    "google-chrome",
    "chrome-headless-shell",
];
pub const BROWSER_ENV: &str = "ADB_CHROMIUM";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

enum Shooter {
    Chromium(PathBuf),
    Custom(String),
}

fn env_value<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsString> {
    env.iter()
        .find(|(k, _)| k.as_os_str() == name)
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `ADB_CHROMIUM`, else the first Chromium-like browser on `PATH`.
pub fn find_browser(env: &[(OsString, OsString)]) -> Result<PathBuf, ToolError> {
    if let Some(explicit) = env_value(env, BROWSER_ENV) {
        let path = PathBuf::from(explicit);
        if is_executable(&path) {
            return Ok(path);
        }
        return Err(tool_err(
            reason::SETUP_REQUIRED,
            format!(
                "{BROWSER_ENV} is {} but that is not an executable file",
                path.display()
            ),
        ));
    }
    if let Some(path_var) = env_value(env, "PATH") {
        for dir in std::env::split_paths(path_var) {
            for name in BROWSER_NAMES {
                let candidate = dir.join(name);
                if is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }
    Err(with_hint(
        tool_err(
            reason::SETUP_REQUIRED,
            "no headless browser is installed in this workspace image, so screenshots are unavailable",
        ),
        format!(
            "The image needs chromium on PATH (or {BROWSER_ENV} set), or devbox.toml can set [screenshot] command."
        ),
    ))
}

/// Console errors and failed loads reported on the browser's stderr. Chromium logs every
/// console message as `INFO:CONSOLE` without its level, so errors are told apart by text.
pub fn page_errors(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter(|line| {
            let console_error = line.contains("CONSOLE")
                && ["Uncaught", "Error", "error", "Failed", "failed"]
                    .iter()
                    .any(|word| line.contains(word));
            console_error || line.contains("net::ERR_") || line.contains("Failed to load resource")
        })
        .map(|line| utf8_head(line.trim(), PAGE_ERROR_BYTES).to_string())
        .take(MAX_PAGE_ERRORS)
        .collect()
}

fn preview_url(port: u16, path: &str) -> Result<String, ToolError> {
    let path = if path.is_empty() { "/" } else { path };
    if path.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(tool_err(
            reason::INVALID_INPUT,
            "the screenshot path must not contain spaces or control characters",
        ));
    }
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let raw = format!("http://127.0.0.1:{port}{path}");
    let url = url::Url::parse(&raw)
        .map_err(|e| tool_err(reason::INVALID_INPUT, format!("screenshot path: {e}")))?;
    if url.host_str() != Some("127.0.0.1") || url.port() != Some(port) {
        return Err(tool_err(
            reason::INVALID_INPUT,
            "the screenshot path must stay on the preview",
        ));
    }
    Ok(url.to_string())
}

fn browser_command(
    ws: &AppWorkspace,
    shooter: &Shooter,
    url: &str,
    out: &Path,
    width: u32,
    height: u32,
) -> Command {
    match shooter {
        Shooter::Chromium(browser) => {
            let mut cmd = Command::new(browser);
            // The pod already confines this process (non-root, no added capabilities, no
            // egress); Chromium's own sandbox needs user namespaces or a setuid helper the
            // pod does not grant, so it runs with --no-sandbox.
            cmd.args([
                "--headless=new",
                "--no-sandbox",
                "--disable-gpu",
                "--disable-dev-shm-usage",
                "--hide-scrollbars",
                "--no-first-run",
                "--no-default-browser-check",
                "--enable-logging=stderr",
                "--log-level=0",
                "--virtual-time-budget=8000",
            ])
            .arg(format!("--window-size={width},{height}"))
            .arg(format!(
                "--user-data-dir={}",
                ws.state_path("chromium").display()
            ))
            .arg(format!("--screenshot={}", out.display()))
            .arg(url)
            .current_dir(&ws.project_root)
            .env_clear()
            .envs(ws.child_env.iter().map(|(k, v)| (k, v)));
            cmd
        }
        Shooter::Custom(command) => {
            let mut cmd = shell_command(command, &ws.project_root, &ws.child_env);
            cmd.env("ADB_SCREENSHOT_URL", url)
                .env("ADB_SCREENSHOT_OUT", out)
                .env("ADB_SCREENSHOT_WIDTH", width.to_string())
                .env("ADB_SCREENSHOT_HEIGHT", height.to_string());
            cmd
        }
    }
}

pub async fn take(
    ws: &AppWorkspace,
    path: &str,
    width: Option<u32>,
    height: Option<u32>,
    cancel: Option<watch::Receiver<bool>>,
) -> Result<ToolResult, ToolError> {
    let cfg = config::load(&ws.project_root)?;
    let (port, health_path) = preview::target(ws);
    if !preview::healthy(port, &health_path).await {
        return Err(with_hint(
            tool_err(
                reason::INVALID_INPUT,
                format!("the preview is not answering on 127.0.0.1:{port}"),
            ),
            "Start it with the preview tool (action start), then take the screenshot.",
        ));
    }
    let url = preview_url(port, path)?;
    let shooter = match cfg.screenshot_command().map_err(config::invalid)? {
        Some(command) => Shooter::Custom(command.to_string()),
        None => Shooter::Chromium(find_browser(&ws.child_env)?),
    };
    let width = width.unwrap_or(DEFAULT_WIDTH).clamp(MIN_SIDE, MAX_WIDTH);
    let height = height.unwrap_or(DEFAULT_HEIGHT).clamp(MIN_SIDE, MAX_HEIGHT);
    let shots = ws.state_path("screenshots");
    fs::create_dir_all(&shots).map_err(|e| internal("cannot create the screenshot folder", e))?;

    let mut last_size = 0usize;
    for scale in SCALES {
        let w = ((f64::from(width) * scale).round() as u32).max(1);
        let h = ((f64::from(height) * scale).round() as u32).max(1);
        let out = shots.join(format!("shot-{}.png", uuid::Uuid::new_v4().as_simple()));
        let cmd = browser_command(ws, &shooter, &url, &out, w, h);
        let mut opts = RunOptions::new(TIMEOUT);
        opts.reap_group = true;
        let run = run_bounded(cmd, opts, cancel.clone()).await;
        let image = fs::read(&out);
        let _ = fs::remove_file(&out);
        let run = run.map_err(|e| internal("cannot start the screenshot browser", e))?;
        match run.end {
            RunEnd::TimedOut => {
                return Err(tool_err(
                    reason::TIMEOUT,
                    format!("the browser did not finish within {} s", TIMEOUT.as_secs()),
                ))
            }
            RunEnd::Cancelled => {
                return Err(tool_err(reason::CANCELLED, "the screenshot was cancelled"))
            }
            RunEnd::Exited(_) => {}
        }
        let image = match image {
            Ok(bytes) if bytes.starts_with(PNG_SIGNATURE) => bytes,
            _ => {
                let code = match run.end {
                    RunEnd::Exited(code) => code,
                    _ => -1,
                };
                return Err(tool_err(
                    reason::RUNTIME_ERROR,
                    format!(
                        "the browser exited with code {code} without writing a PNG. Its stderr ends:\n{}",
                        crate::util::utf8_tail(run.stderr.as_bytes(), 2048).0
                    ),
                ));
            }
        };
        if image.len() <= limits::MAX_SCREENSHOT_BYTES {
            return Ok(ToolResult::Screenshot {
                mime: "image/png".to_string(),
                data_b64: BASE64.encode(&image),
                width: w,
                height: h,
                page_errors: page_errors(&run.stderr),
            });
        }
        last_size = image.len();
    }
    Err(with_hint(
        tool_err(
            reason::INVALID_INPUT,
            format!(
                "the screenshot is {last_size} bytes even at half size; the limit is {}",
                limits::MAX_SCREENSHOT_BYTES
            ),
        ),
        "Ask for a smaller width and height.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_errors_pick_console_errors_and_failed_loads() {
        let stderr = "\
[1220/101010.1:INFO:CONSOLE(12)] \"Uncaught TypeError: x is undefined\", source: http://127.0.0.1:5173/src/main.ts (12)
[1220/101010.2:INFO:CONSOLE(3)] \"hello\", source: http://127.0.0.1:5173/ (3)
[1220/101010.3:ERROR:network] Failed to load resource: net::ERR_CONNECTION_REFUSED
[1220/101010.4:WARNING:gpu] noise
";
        let errors = page_errors(stderr);
        assert_eq!(errors.len(), 2);
        assert!(errors[0].contains("Uncaught TypeError"));
        assert!(errors[1].contains("ERR_CONNECTION_REFUSED"));
    }

    #[test]
    fn urls_stay_on_the_preview() {
        assert_eq!(preview_url(5173, "").unwrap(), "http://127.0.0.1:5173/");
        assert_eq!(
            preview_url(5173, "milestones?team=ops").unwrap(),
            "http://127.0.0.1:5173/milestones?team=ops"
        );
        assert!(preview_url(5173, "/a b").is_err());
        for tricky in ["@evil.example.com/", "//evil.example.com/x"] {
            let url = url::Url::parse(&preview_url(5173, tricky).unwrap()).unwrap();
            assert_eq!(url.host_str(), Some("127.0.0.1"), "{tricky}");
        }
    }

    #[test]
    fn missing_browser_is_setup_required() {
        let tmp = tempfile::tempdir().unwrap();
        let env = vec![(OsString::from("PATH"), tmp.path().as_os_str().to_owned())];
        assert_eq!(find_browser(&env).unwrap_err().reason, "setup_required");
        let env = vec![(
            OsString::from(BROWSER_ENV),
            OsString::from("/nonexistent/chrome"),
        )];
        assert_eq!(find_browser(&env).unwrap_err().reason, "setup_required");
    }
}
