//! Validation of identifiers that reach URL paths, headers or idempotency keys.

use agent_devbox_protocol::ErrorCode;

use crate::error::{CliError, CliResult};

/// A fresh idempotency key: 128 random bits as lowercase hex.
pub fn new_request_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn is_token(s: &str, min: usize, max: usize, extra: &[u8]) -> bool {
    (min..=max).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// Uses the caller's key when given (so a retry repeats the same operation), otherwise a new one.
pub fn request_id_or_new(given: Option<String>) -> CliResult<String> {
    match given {
        None => Ok(new_request_id()),
        Some(id) if is_token(&id, 8, 128, b"-_") => Ok(id),
        Some(id) => Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("invalid request id `{id}`"),
            "Use 8-128 letters, digits, `-` or `_`, or leave it out to generate one.",
        )),
    }
}

/// App IDs are 12 lowercase alphanumerics and slugs are lowercase words joined by `-`.
/// Both end up as one URL path segment, so nothing else is accepted.
pub fn validate_app_ref(app: &str) -> CliResult<()> {
    let ok = (1..=64).contains(&app.len())
        && !app.starts_with('-')
        && !app.ends_with('-')
        && app
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("invalid app `{app}` (expected an app ID or slug)"),
            "Run `agent-devbox app list` to see app IDs and slugs.",
        ))
    }
}

/// A full or abbreviated Git commit ID.
pub fn validate_commit(commit: &str) -> CliResult<()> {
    if (7..=64).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("invalid commit `{commit}`"),
            "Use a commit ID from `agent-devbox app history <app>`.",
        ))
    }
}

pub fn validate_confirmation_id(id: &str) -> CliResult<()> {
    if is_token(id, 1, 128, b"-_") {
        Ok(())
    } else {
        Err(CliError::new(
            ErrorCode::InvalidInput,
            format!("invalid confirmation id `{id}`"),
        ))
    }
}

/// Writer session IDs travel in a header and in a child's environment.
pub fn is_valid_editor_session_id(id: &str) -> bool {
    is_token(id, 1, 128, b"-_.")
}

/// A workspace name or ID; both are one URL path segment.
pub fn validate_workspace_ref(name_or_id: &str) -> CliResult<()> {
    if agent_devbox_protocol::is_valid_workspace_name(name_or_id) {
        Ok(())
    } else {
        Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("invalid workspace `{name_or_id}` (expected a name or an ID)"),
            "Run `agent-devbox ws list` to see workspace names and IDs.",
        ))
    }
}

pub fn validate_workspace_id(id: &str) -> CliResult<()> {
    if agent_devbox_protocol::is_valid_workspace_id(id) {
        Ok(())
    } else {
        Err(CliError::new(
            ErrorCode::InvalidInput,
            format!("invalid workspace id `{id}`"),
        ))
    }
}

#[test]
fn identifiers_reject_path_and_header_injection() {
    for bad in ["", "../admin", "a/b", "A", "-x", "x-", "a b", "a%2f"] {
        assert!(validate_app_ref(bad).is_err(), "{bad}");
    }
    for good in ["k3x9q2m7a1bc", "milestone-tracker"] {
        assert!(validate_app_ref(good).is_ok(), "{good}");
    }
    assert!(validate_commit("abc1234").is_ok());
    assert!(validate_commit("abc12").is_err());
    assert!(validate_commit("zzzzzzzz").is_err());
    assert!(!is_valid_editor_session_id("a\r\nb"));
    assert!(is_valid_editor_session_id("es_0123.abc-x"));
    assert_eq!(new_request_id().len(), 32);
    assert_ne!(new_request_id(), new_request_id());
    assert!(request_id_or_new(Some("short".into())).is_err());
    assert_eq!(
        request_id_or_new(Some("retry-0001".into())).unwrap(),
        "retry-0001"
    );
}
