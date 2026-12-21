//! The management API as the helper sees it: app context, saved source and saves, all
//! authenticated with the workspace token.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_devbox_protocol::{
    app_routes, reasons, ErrorBody, ErrorCode, PodAppContext, SaveRequest, SaveResponse,
    SourceSnapshot, ToolError,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::util::reason;

/// A save uploads up to 12 MiB of source as base64; allow more than the default timeout.
const SAVE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_FILES_IN_MESSAGE: usize = 20;
/// Waits before sending a request again that the API refused with `app_busy` (another read
/// or save of the app is in flight). After the last wait the refusal is returned.
const BUSY_WAITS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(750),
    Duration::from_secs(2),
];

#[derive(Debug, Clone)]
pub struct PodApi {
    base: String,
    token_file: PathBuf,
    client: reqwest::Client,
    save_timeout: Duration,
    busy_waits: Vec<Duration>,
}

#[derive(Debug, Clone)]
pub enum ApiError {
    /// The request did not complete (network, token file, unreadable body).
    Transport(String),
    /// The API answered with an error envelope.
    Server { status: u16, error: ErrorBody },
}

impl ApiError {
    /// `details.reason` of a refusal.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Server { error, .. } => error.details.as_ref()?.get("reason")?.as_str(),
            Self::Transport(_) => None,
        }
    }

    /// Another read or save of the app is in flight on the server. Nothing was done; the
    /// same request goes again after a short wait.
    pub fn is_busy(&self) -> bool {
        self.reason() == Some(reasons::APP_BUSY)
    }

    /// True when the answer settles the request: the API refused it for good and changed
    /// nothing. A transport failure or a 5xx (a gateway timeout, a crash mid-save) leaves it
    /// open, since the save may have landed; so does `app_busy`, which asks for the same
    /// request again. Only the identical request may then be sent again.
    pub fn is_definitive(&self) -> bool {
        matches!(self, Self::Server { status, .. } if *status < 500) && !self.is_busy()
    }

    pub fn into_tool_error(self) -> ToolError {
        match self {
            Self::Transport(message) => ToolError {
                reason: reason::INTERNAL.into(),
                message: format!("could not reach the management API: {message}"),
                hint: Some(
                    "Retry in a moment. Retry a save with the same request_id so it is not applied twice."
                        .into(),
                ),
            },
            Self::Server { error, .. } => tool_error_from_body(&error),
        }
    }
}

impl PodApi {
    pub fn new(api_url: &str, token_file: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            base: api_url.trim().trim_end_matches('/').to_string(),
            token_file: token_file.to_path_buf(),
            client: crate::build_http_client()?,
            save_timeout: SAVE_TIMEOUT,
            busy_waits: BUSY_WAITS.to_vec(),
        })
    }

    /// How long a save waits for its answer before it counts as unanswered.
    pub fn with_save_timeout(mut self, timeout: Duration) -> Self {
        self.save_timeout = timeout;
        self
    }

    /// The waits between attempts while the API answers `app_busy`; one attempt more than
    /// there are waits.
    pub fn with_busy_waits(mut self, waits: &[Duration]) -> Self {
        self.busy_waits = waits.to_vec();
        self
    }

    /// Sends the same request again while the API answers `app_busy`, a few times.
    async fn while_busy<T, F, Fut>(&self, mut call: F) -> Result<T, ApiError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        for wait in &self.busy_waits {
            match call().await {
                Err(err) if err.is_busy() => tokio::time::sleep(*wait).await,
                other => return other,
            }
        }
        call().await
    }

    fn url(&self, route: &str) -> String {
        format!("{}{route}", self.base)
    }

    fn token(&self) -> Result<String, ApiError> {
        crate::read_token_file(&self.token_file).map_err(|e| ApiError::Transport(format!("{e:#}")))
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<(u16, String), ApiError> {
        let resp = req
            .bearer_auth(self.token()?)
            .send()
            .await
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        Ok((status, body))
    }

    /// `None` when the workspace has no app (HTTP 404).
    pub async fn app_context(&self) -> Result<Option<PodAppContext>, ApiError> {
        self.while_busy(move || async move {
            let (status, body) = self
                .send(self.client.get(self.url(app_routes::POD_APP)))
                .await?;
            if status == 404 {
                return Ok(None);
            }
            parse_body(status, &body).map(Some)
        })
        .await
    }

    pub async fn source(&self) -> Result<SourceSnapshot, ApiError> {
        self.while_busy(move || async move {
            let (status, body) = self
                .send(self.client.get(self.url(app_routes::POD_APP_SOURCE)))
                .await?;
            parse_body(status, &body)
        })
        .await
    }

    /// Sends `req` as it is, again while the API answers `app_busy`.
    pub async fn save(&self, req: &SaveRequest) -> Result<SaveResponse, ApiError> {
        self.while_busy(move || async move {
            let (status, body) = self
                .send(
                    self.client
                        .post(self.url(app_routes::POD_APP_SAVE))
                        .timeout(self.save_timeout)
                        .json(req),
                )
                .await?;
            parse_body(status, &body)
        })
        .await
    }
}

/// Accepts the standard envelope and, for success, a bare body.
fn parse_body<T: DeserializeOwned>(status: u16, body: &str) -> Result<T, ApiError> {
    let fallback = |message: String| ApiError::Server {
        status,
        error: ErrorBody {
            code: crate::http_status_to_error_code(status),
            message,
            hint: None,
            details: None,
        },
    };
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return Err(fallback(format!(
            "unexpected response from the management API (HTTP {status})"
        )));
    };
    if let Some(error) = value.get("error") {
        if value.get("ok") != Some(&Value::Bool(true)) {
            return Err(match serde_json::from_value::<ErrorBody>(error.clone()) {
                Ok(error) => ApiError::Server { status, error },
                Err(_) => fallback(format!(
                    "the management API refused the request (HTTP {status})"
                )),
            });
        }
    }
    if !(200..300).contains(&status) {
        return Err(fallback(format!(
            "the management API refused the request (HTTP {status})"
        )));
    }
    let data = match value.get("data") {
        Some(data) if value.get("ok") == Some(&Value::Bool(true)) => data.clone(),
        _ => value,
    };
    serde_json::from_value(data).map_err(|e| {
        ApiError::Transport(format!(
            "the management API answered with an unexpected body: {e}"
        ))
    })
}

pub(crate) fn error_code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| reason::INTERNAL.to_string())
}

/// Maps the server's error envelope into a tool error without losing `details.reason` or
/// the files in `details.files` (strings or `RejectedFile` objects).
pub fn tool_error_from_body(err: &ErrorBody) -> ToolError {
    let details = err.details.as_ref();
    let reason = details
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error_code_name(err.code));
    let files: Vec<String> = details
        .and_then(|d| d.get("files"))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(describe_file).collect())
        .unwrap_or_default();
    let mut message = err.message.clone();
    if !files.is_empty() {
        message.push_str(": ");
        message.push_str(&name_list(&files));
    }
    let hint = err
        .hint
        .clone()
        .or_else(|| default_hint(&reason).map(str::to_string));
    ToolError {
        reason,
        message,
        hint,
    }
}

fn describe_file(item: &Value) -> Option<String> {
    match item {
        Value::String(path) => Some(path.clone()),
        Value::Object(obj) => {
            let path = obj.get("path")?.as_str()?;
            let detail = obj
                .get("detail")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .or_else(|| obj.get("reason").and_then(Value::as_str));
            Some(match detail {
                Some(detail) => format!("{path} ({detail})"),
                None => path.to_string(),
            })
        }
        _ => None,
    }
}

/// `a; b; c` with at most twenty names and a count of the rest.
pub(crate) fn name_list(names: &[String]) -> String {
    let mut out = names
        .iter()
        .take(MAX_FILES_IN_MESSAGE)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if names.len() > MAX_FILES_IN_MESSAGE {
        out.push_str(&format!(
            "; and {} more",
            names.len() - MAX_FILES_IN_MESSAGE
        ));
    }
    out
}

pub(crate) fn default_hint(reason: &str) -> Option<&'static str> {
    Some(match reason {
        reasons::DEPENDENCIES_FROZEN => {
            "Dependencies are fixed by the template version. Restore these files (undo the edit, or sync), then offer a supported alternative or a template upgrade request."
        }
        reasons::SAVE_PARENT_MISMATCH => {
            "The saved draft changed since this disk was hydrated or last saved. Check status, then sync (force discards the edits on this disk) or ask the owner which version to keep."
        }
        reasons::SAVE_TOO_LARGE => {
            "Delete or shrink the large files, or keep generated output in an ignored directory such as dist/."
        }
        reasons::WORKSPACE_DIRTY => {
            "Save first, or sync with force to discard the edits on this disk."
        }
        reasons::REVISION_MISMATCH => "Read the file again and retry with its current revision.",
        reasons::PATH_OUTSIDE_PROJECT => "Use a path relative to the project root.",
        reasons::APP_BUSY => {
            "Another read or save of this app is still running. Retry in a moment with the same request_id."
        }
        reasons::TEMPLATE_UNKNOWN => {
            "An administrator must install this app's template version before any save can succeed. Tell the owner; the edits stay on this disk."
        }
        reasons::RESTORE_PENDING => {
            "The service was restored from a backup and an administrator must run `admin reconcile` first. The edits stay on this disk; save again later."
        }
        _ => return None,
    })
}

/// The JSON error envelope body for a tool error, for `workspace-ctl --json`.
pub fn error_body_from_tool(err: &ToolError) -> ErrorBody {
    let code = match err.reason.as_str() {
        reason::INVALID_INPUT | reasons::PATH_OUTSIDE_PROJECT => ErrorCode::InvalidInput,
        reason::NOT_FOUND => ErrorCode::NotFound,
        reason::TIMEOUT => ErrorCode::Timeout,
        reason::SETUP_REQUIRED => ErrorCode::SetupRequired,
        reason::RUNTIME_ERROR => ErrorCode::RuntimeError,
        reasons::DEPENDENCIES_FROZEN
        | reasons::SAVE_PARENT_MISMATCH
        | reasons::WORKSPACE_DIRTY
        | reasons::REVISION_MISMATCH
        | reasons::SAVE_TOO_LARGE
        | reasons::APP_BUSY
        | reasons::TEMPLATE_UNKNOWN
        | reasons::RESTORE_PENDING => ErrorCode::Conflict,
        "unauthorized" => ErrorCode::Unauthorized,
        "access_denied" => ErrorCode::AccessDenied,
        "conflict" => ErrorCode::Conflict,
        _ => ErrorCode::Internal,
    };
    ErrorBody {
        code,
        message: err.message.clone(),
        hint: err.hint.clone(),
        details: Some(serde_json::json!({ "reason": err.reason })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_errors_keep_reason_and_file_names() {
        let body = ErrorBody {
            code: ErrorCode::Conflict,
            message: "the save changes dependency files".into(),
            hint: None,
            details: Some(serde_json::json!({
                "reason": "dependencies_frozen",
                "files": [
                    {"path": "frontend/pnpm-lock.yaml", "reason": "frozen_file_changed", "detail": "this file was changed"},
                    "backend/uv.lock"
                ]
            })),
        };
        let err = tool_error_from_body(&body);
        assert_eq!(err.reason, reasons::DEPENDENCIES_FROZEN);
        assert!(err
            .message
            .contains("frontend/pnpm-lock.yaml (this file was changed)"));
        assert!(err.message.contains("backend/uv.lock"));
        assert!(err.hint.is_some());

        let plain = tool_error_from_body(&ErrorBody {
            code: ErrorCode::NotFound,
            message: "no app".into(),
            hint: Some("ask".into()),
            details: None,
        });
        assert_eq!(plain.reason, "not_found");
        assert_eq!(plain.hint.as_deref(), Some("ask"));
    }

    #[test]
    fn bodies_parse_with_or_without_an_envelope() {
        let ctx: Value = parse_body(
            200,
            r#"{"ok":true,"data":{"commit":"c1","tree_digest":"d","files":[]}}"#,
        )
        .unwrap();
        assert_eq!(ctx["commit"], "c1");
        let bare: Value = parse_body(200, r#"{"commit":"c2"}"#).unwrap();
        assert_eq!(bare["commit"], "c2");
        let err = parse_body::<Value>(
            409,
            r#"{"ok":false,"error":{"code":"conflict","message":"moved","details":{"reason":"save_parent_mismatch"}}}"#,
        )
        .unwrap_err();
        assert!(err.is_definitive(), "a refusal settles the request");
        assert_eq!(err.into_tool_error().reason, reasons::SAVE_PARENT_MISMATCH);
        let err = parse_body::<Value>(502, "bad gateway").unwrap_err();
        assert!(
            !err.is_definitive(),
            "a gateway error may hide a save that landed"
        );
        assert_eq!(err.into_tool_error().reason, "internal");
        assert!(!ApiError::Transport("reset".into()).is_definitive());
    }
}
