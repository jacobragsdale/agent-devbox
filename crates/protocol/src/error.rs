use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stable CLI exit codes following `agent-cli` / `agent-plugins` conventions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitCode {
    Ok = 0,
    Internal = 1,
    Usage = 2,
    SetupOrAccess = 3,
    NotFound = 4,
    Conflict = 5,
    /// The work was saved, but the app has a problem that must be fixed.
    CheckFailed = 6,
    Auth = 7,
    Timeout = 124,
}

impl ExitCode {
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Machine-readable error code carried in JSON error envelopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Internal,
    InvalidInput,
    SetupRequired,
    AccessDenied,
    NotFound,
    Conflict,
    Unauthorized,
    DirectoryUnavailable,
    Timeout,
    RuntimeError,
}

impl ErrorCode {
    pub fn exit_code(self) -> ExitCode {
        match self {
            Self::Internal | Self::RuntimeError | Self::DirectoryUnavailable => ExitCode::Internal,
            Self::InvalidInput => ExitCode::Usage,
            Self::SetupRequired | Self::AccessDenied => ExitCode::SetupOrAccess,
            Self::NotFound => ExitCode::NotFound,
            Self::Conflict => ExitCode::Conflict,
            Self::Unauthorized => ExitCode::Auth,
            Self::Timeout => ExitCode::Timeout,
        }
    }

    pub fn http_status(self) -> u16 {
        match self {
            Self::InvalidInput => 400,
            Self::Unauthorized => 401,
            Self::AccessDenied => 403,
            Self::NotFound => 404,
            Self::Conflict => 409,
            Self::Timeout => 504,
            Self::DirectoryUnavailable => 503,
            Self::SetupRequired => 412,
            Self::Internal | Self::RuntimeError => 500,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// Standard JSON response envelope emitted by both CLI (`--json`) and API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Envelope<T> {
    Ok { ok: bool, data: T },
    Err { ok: bool, error: ErrorBody },
}

impl<T> Envelope<T> {
    pub fn ok(data: T) -> Self {
        Self::Ok { ok: true, data }
    }

    pub fn err(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Err {
            ok: false,
            error: ErrorBody {
                code,
                message: message.into(),
                hint: None,
                details: None,
            },
        }
    }

    pub fn err_with_hint(
        code: ErrorCode,
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self::Err {
            ok: false,
            error: ErrorBody {
                code,
                message: message.into(),
                hint: Some(hint.into()),
                details: None,
            },
        }
    }

    pub fn err_full(error: ErrorBody) -> Self {
        Self::Err { ok: false, error }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_serializes_cleanly() {
        let ok = Envelope::ok(serde_json::json!({"id": "fi/python-data"}));
        let v = serde_json::to_value(&ok).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["data"]["id"], "fi/python-data");

        let err: Envelope<Value> =
            Envelope::err_with_hint(ErrorCode::SetupRequired, "stopped", "run open");
        let ev = serde_json::to_value(&err).unwrap();
        assert_eq!(ev["ok"], false);
        assert_eq!(ev["error"]["code"], "setup_required");
        assert_eq!(ev["error"]["hint"], "run open");
        assert_eq!(
            ErrorCode::SetupRequired.exit_code(),
            ExitCode::SetupOrAccess
        );
        assert_eq!(ErrorCode::Timeout.exit_code().as_i32(), 124);
    }
}
