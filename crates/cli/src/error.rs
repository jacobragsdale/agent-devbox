use agent_devbox_protocol::{reasons, Envelope, ErrorBody, ErrorCode, ExitCode, ToolError};
use serde_json::{json, Value};

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct CliError {
    pub code: ErrorCode,
    pub message: String,
    pub hint: Option<String>,
    pub details: Option<Value>,
}

impl CliError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
            details: None,
        }
    }

    pub fn with_hint(code: ErrorCode, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: Some(hint.into()),
            details: None,
        }
    }

    /// Adds the idempotency key, so a caller whose answer was lost can repeat the change.
    pub fn with_request_id(mut self, id: &str) -> Self {
        if let Value::Object(map) = self.details.get_or_insert_with(|| json!({})) {
            map.insert("request_id".into(), json!(id));
        }
        self
    }

    pub fn detail(&self, key: &str) -> Option<&str> {
        self.details.as_ref()?.get(key)?.as_str()
    }

    pub fn from_body(body: ErrorBody) -> Self {
        Self {
            code: body.code,
            message: body.message,
            hint: body.hint,
            details: body.details,
        }
    }

    pub fn exit_code(&self) -> ExitCode {
        self.code.exit_code()
    }

    pub fn into_envelope<T>(self) -> Envelope<T> {
        Envelope::err_full(ErrorBody {
            code: self.code,
            message: self.message,
            hint: self.hint,
            details: self.details,
        })
    }
}

pub type CliResult<T> = Result<T, CliError>;

/// For MCP results, which have no details: the reason is `details.reason` or the error code,
/// and the request ID goes into the message.
impl From<CliError> for ToolError {
    fn from(err: CliError) -> Self {
        let code = json!(err.code);
        let reason = err.detail("reason").or(code.as_str()).unwrap_or("internal");
        let mut message = err.message.clone();
        if reason == reasons::AMBIGUOUS_NAME {
            message = crate::explain::with_candidates(message, err.details.as_ref());
        }
        let tool = ToolError {
            reason: reason.to_string(),
            message,
            hint: err.hint.clone(),
        };
        match err.detail("request_id") {
            Some(id) => with_retry_id(tool, id),
            None => tool,
        }
    }
}

/// Names the ID that repeats a change whose outcome is not known.
pub fn with_retry_id(mut err: ToolError, request_id: &str) -> ToolError {
    err.message.push_str(&format!(
        "\nrequest_id: {request_id} (pass it again to retry this same change; it is applied at most once)"
    ));
    err
}
