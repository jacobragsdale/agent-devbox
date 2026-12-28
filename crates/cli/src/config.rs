use std::path::{Path, PathBuf};

use agent_devbox_protocol::ErrorCode;
use url::Url;

use crate::error::{CliError, CliResult};

/// How requests authenticate to the control plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMode {
    /// Development servers only: `AGENT_DEVBOX_DEV_USER` and `AGENT_DEVBOX_DEV_GROUPS`.
    DevHeader {
        user: String,
        groups: Option<String>,
    },
    /// Windows sign-in.
    Negotiate,
}

impl AuthMode {
    pub fn from_env() -> Self {
        match first_env(&["AGENT_DEVBOX_DEV_USER"]) {
            Some(user) => Self::DevHeader {
                user,
                groups: first_env(&["AGENT_DEVBOX_DEV_GROUPS"]),
            },
            None => Self::Negotiate,
        }
    }

    pub fn describe(&self) -> &'static str {
        match self {
            Self::DevHeader { .. } => "dev_header",
            Self::Negotiate => "sspi_negotiate",
        }
    }
}

/// Resolves the CLI state directory. Honors `AGENT_DEVBOX_STATE_DIR` for isolated tests.
pub fn resolve_state_dir() -> CliResult<PathBuf> {
    if let Ok(override_dir) = std::env::var("AGENT_DEVBOX_STATE_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let base = dirs::data_local_dir().ok_or_else(|| {
        CliError::with_hint(
            ErrorCode::SetupRequired,
            "unable to determine platform local data directory",
            "Set AGENT_DEVBOX_STATE_DIR to a writable directory.",
        )
    })?;
    Ok(base.join("agent-devbox"))
}

pub fn spill_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("spill")
}

/// Validates and normalizes the control-plane base URL (stripping trailing slashes).
pub fn parse_base_url(raw: &str) -> CliResult<Url> {
    let url = Url::parse(raw.trim()).map_err(|e| {
        CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("invalid control-plane URL `{raw}`: {e}"),
            "Pass --url https://devbox.contoso.internal or set AGENT_DEVBOX_URL.",
        )
    })?;
    match url.scheme() {
        "https" | "http" => {}
        other => {
            return Err(CliError::with_hint(
                ErrorCode::InvalidInput,
                format!("unsupported URL scheme `{other}` (expected http or https)"),
                "Pass an http:// or https:// control-plane URL.",
            ));
        }
    }
    if url.host_str().is_none() {
        return Err(CliError::new(
            ErrorCode::InvalidInput,
            format!("control-plane URL `{raw}` is missing a host"),
        ));
    }
    // The URL is printed.
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CliError::new(
            ErrorCode::InvalidInput,
            "the control-plane URL must not contain credentials",
        ));
    }
    Ok(url)
}

/// Proxy environment snapshot.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ProxyEnv {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub no_proxy: Option<String>,
}

impl ProxyEnv {
    pub fn from_env() -> Self {
        Self {
            http_proxy: first_env(&["HTTP_PROXY", "http_proxy"]),
            https_proxy: first_env(&["HTTPS_PROXY", "https_proxy"]),
            no_proxy: first_env(&["NO_PROXY", "no_proxy"]),
        }
    }

    /// For display: user names and passwords in the proxy URLs are masked.
    pub fn redacted(self) -> Self {
        Self {
            http_proxy: self.http_proxy.map(|url| mask_userinfo(&url)),
            https_proxy: self.https_proxy.map(|url| mask_userinfo(&url)),
            no_proxy: self.no_proxy,
        }
    }
}

/// `http://user:pass@host` as `http://***@host`. Works without a scheme and on a value that is
/// not a URL: everything before the last `@` goes, except a leading scheme.
fn mask_userinfo(value: &str) -> String {
    let Some((userinfo, host)) = value.rsplit_once('@') else {
        return value.to_string();
    };
    let scheme = ["http://", "https://"]
        .into_iter()
        .find(|s| userinfo.starts_with(s))
        .unwrap_or_default();
    format!("{scheme}***@{host}")
}

fn first_env(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Validates an environment ID (`<sbu>/<name>`) and returns its two slug components.
pub fn parse_env_id(id: &str) -> CliResult<(&str, &str)> {
    let (sbu, name) = id.split_once('/').ok_or_else(|| {
        CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("invalid environment id `{id}` (expected `<sbu>/<name>`)"),
            "Leave out --env: `create` says which ones there are when it needs to know.",
        )
    })?;
    if !agent_devbox_protocol::is_valid_slug(sbu) || !agent_devbox_protocol::is_valid_slug(name) {
        return Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("invalid environment id `{id}` (components must be lowercase slugs)"),
            "Leave out --env: `create` says which ones there are when it needs to know.",
        ));
    }
    Ok((sbu, name))
}
