use agent_devbox_protocol::{Envelope, ErrorBody, ErrorCode, ExitCode};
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
