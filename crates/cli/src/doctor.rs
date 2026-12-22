use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::client::ApiClient;
use crate::config::{AuthMode, ProxyEnv};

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
            detail: format!("authenticated as {}", me.upn),
            hint: None,
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "api_whoami".to_string(),
            status: CheckStatus::Fail,
            detail: e.message,
            hint: e.hint,
        }),
    }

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
