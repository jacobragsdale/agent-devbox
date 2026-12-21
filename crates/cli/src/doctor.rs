use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::client::ApiClient;
use crate::config::{AuthMode, ProxyEnv};
use crate::editor::tool_path;
use crate::ssh::check_ssh_dir_permissions;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub overall_ok: bool,
    pub url: String,
    pub auth_mode: String,
    pub state_dir: String,
    pub proxy: ProxyEnv,
    pub checks: Vec<DoctorCheck>,
}

pub async fn run_doctor(client: &ApiClient, state_dir: &Path) -> DoctorReport {
    let mut checks = Vec::new();
    // Redacted before anything reads it: proxy URLs may hold a password.
    let proxy = ProxyEnv::from_env().redacted();

    // 1. Config / URL
    checks.push(DoctorCheck {
        name: "config_url".to_string(),
        status: CheckStatus::Ok,
        detail: format!("control-plane URL: {}", client.base_url()),
        hint: None,
    });

    // 2. Proxy environment
    let proxy_detail = match (&proxy.https_proxy, &proxy.http_proxy, &proxy.no_proxy) {
        (None, None, None) => "no proxy environment variables set".to_string(),
        _ => format!(
            "HTTPS_PROXY={} HTTP_PROXY={} NO_PROXY={}",
            proxy.https_proxy.as_deref().unwrap_or("-"),
            proxy.http_proxy.as_deref().unwrap_or("-"),
            proxy.no_proxy.as_deref().unwrap_or("-")
        ),
    };
    checks.push(DoctorCheck {
        name: "proxy_env".to_string(),
        status: CheckStatus::Ok,
        detail: proxy_detail,
        hint: None,
    });

    // 3. Auth mode
    let auth_status = match client.auth() {
        AuthMode::DevHeader { .. } => CheckStatus::Ok,
        AuthMode::Negotiate if cfg!(windows) => CheckStatus::Ok,
        AuthMode::Negotiate => CheckStatus::Warn,
    };
    let auth_hint = match client.auth() {
        AuthMode::Negotiate if !cfg!(windows) => Some(
            "Windows sign-in needs Windows; against a development server, set AGENT_DEVBOX_DEV_USER."
                .to_string(),
        ),
        _ => None,
    };
    checks.push(DoctorCheck {
        name: "auth_mode".to_string(),
        status: auth_status,
        detail: format!("auth mode: {}", client.auth().describe()),
        hint: auth_hint,
    });

    // 4. API /healthz + TLS reachability
    match client.healthz().await {
        Ok(body) => checks.push(DoctorCheck {
            name: "api_healthz".to_string(),
            status: CheckStatus::Ok,
            detail: format!("reachable ({body})"),
            hint: None,
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "api_healthz".to_string(),
            status: CheckStatus::Fail,
            detail: e.message,
            hint: e.hint,
        }),
    }

    // 5. API /api/v1/whoami
    match client.whoami().await {
        Ok(me) => checks.push(DoctorCheck {
            name: "api_whoami".to_string(),
            status: CheckStatus::Ok,
            detail: format!(
                "authenticated as {} (running {}/{}, total {}/{})",
                me.upn,
                me.quota.running_workspaces,
                me.quota.max_running_workspaces,
                me.quota.total_workspaces,
                me.quota.max_total_workspaces
            ),
            hint: None,
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "api_whoami".to_string(),
            status: CheckStatus::Fail,
            detail: e.message,
            hint: e.hint,
        }),
    }

    // 6. OpenSSH client presence + version
    checks.push(check_tool_version("openssh", "ssh", &["-V"], true));

    // 6b. The SSH client app sessions use, and what is known about piping its stdin.
    checks.push(check_session_ssh());
    checks.push(session_stdin_guidance());

    // 7. Cursor and VS Code presence (optional; warn if missing)
    checks.push(check_tool_version(
        "cursor",
        "cursor",
        &["--version"],
        false,
    ));
    checks.push(check_tool_version("vscode", "code", &["--version"], false));

    // 8. SSH key/config directory permissions
    let (perm_ok, perm_detail) = check_ssh_dir_permissions(state_dir);
    checks.push(DoctorCheck {
        name: "ssh_dir_permissions".to_string(),
        status: if perm_ok {
            CheckStatus::Ok
        } else {
            CheckStatus::Fail
        },
        detail: perm_detail,
        hint: if perm_ok {
            None
        } else {
            Some("Restrict SSH directory permissions to owner only (chmod 0700).".to_string())
        },
    });

    let overall_ok = checks.iter().all(|c| c.status != CheckStatus::Fail);

    DoctorReport {
        overall_ok,
        url: client.base_url().to_string(),
        auth_mode: client.auth().describe().to_string(),
        state_dir: state_dir.to_string_lossy().to_string(),
        proxy,
        checks,
    }
}

fn check_tool_version(name: &str, bin: &str, args: &[&str], required: bool) -> DoctorCheck {
    match tool_path(bin).and_then(|path| Command::new(path).args(args).output()) {
        Ok(out) => {
            // `ssh -V` prints to stderr; `cursor --version` / `code --version` print to stdout.
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let first = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("present");
            if out.status.success() {
                DoctorCheck {
                    name: name.to_string(),
                    status: CheckStatus::Ok,
                    detail: first.to_string(),
                    hint: None,
                }
            } else {
                DoctorCheck {
                    name: name.to_string(),
                    status: if required {
                        CheckStatus::Fail
                    } else {
                        CheckStatus::Warn
                    },
                    detail: format!("{bin} exited with {}", out.status),
                    hint: None,
                }
            }
        }
        Err(e) => DoctorCheck {
            name: name.to_string(),
            status: if required {
                CheckStatus::Fail
            } else {
                CheckStatus::Warn
            },
            detail: format!("{bin} not found: {e}"),
            hint: if required {
                Some(format!("Install {bin} and ensure it is on PATH."))
            } else {
                Some(format!(
                    "Optional: install {bin} to launch it via `agent-devbox open`."
                ))
            },
        },
    }
}

fn check_session_ssh() -> DoctorCheck {
    let program = crate::session::ssh_program();
    let source = if std::env::var_os(crate::session::SSH_ENV).is_some_and(|v| !v.is_empty()) {
        format!("from {}", crate::session::SSH_ENV)
    } else {
        "default on PATH".to_string()
    };
    let shown = program.to_string_lossy().to_string();
    match Command::new(&program).arg("-V").output() {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stderr).to_string()
                + &String::from_utf8_lossy(&out.stdout);
            let version = text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("version unknown")
                .to_string();
            DoctorCheck {
                name: "session_ssh".to_string(),
                status: if out.status.success() {
                    CheckStatus::Ok
                } else {
                    CheckStatus::Fail
                },
                detail: format!("app sessions use `{shown}` ({source}): {version}"),
                hint: None,
            }
        }
        Err(e) => DoctorCheck {
            name: "session_ssh".to_string(),
            status: CheckStatus::Fail,
            detail: format!("app sessions use `{shown}` ({source}), which did not run: {e}"),
            hint: Some(format!(
                "Install OpenSSH or set {} to the full path of an ssh client.",
                crate::session::SSH_ENV
            )),
        },
    }
}

/// Whether piped stdin works is only known once a session runs, so this reports the lab
/// guidance (docs/phase0-report.md) instead of guessing.
fn session_stdin_guidance() -> DoctorCheck {
    let configured = std::env::var_os(crate::session::SSH_ENV).is_some_and(|v| !v.is_empty());
    // PORT: confirm which SSH client and shell are approved on the corporate desktop.
    let windows_default = cfg!(windows) && !configured;
    DoctorCheck {
        name: "session_stdin".to_string(),
        status: if windows_default {
            CheckStatus::Warn
        } else {
            CheckStatus::Ok
        },
        detail: "unknown until an app session connects (app_open in a chat)".to_string(),
        hint: Some(if cfg!(windows) {
            format!(
                "In the lab, inbox Windows OpenSSH stalled on piped stdin and Git for Windows OpenSSH worked. If sessions time out while connecting, set {}=C:\\Program Files\\Git\\usr\\bin\\ssh.exe.",
                crate::session::SSH_ENV
            )
        } else {
            format!(
                "If sessions time out while connecting, set {} to a different OpenSSH client.",
                crate::session::SSH_ENV
            )
        }),
    }
}
