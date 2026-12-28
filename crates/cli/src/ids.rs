//! Validation of identifiers that reach URL paths or idempotency keys.

use agent_devbox_protocol::ErrorCode;

use crate::error::{CliError, CliResult};

/// A fresh idempotency key: 128 random bits as lowercase hex.
pub fn new_request_id() -> String {
    format!("{:032x}", rand::random::<u128>())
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
            "Run `agent-devbox list` to see the apps.",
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
            format!("invalid version `{commit}`"),
            "Use a version from `agent-devbox history`.",
        ))
    }
}

#[test]
fn identifiers_reject_path_injection() {
    for bad in ["", "../admin", "a/b", "A", "-x", "x-", "a b", "a%2f"] {
        assert!(validate_app_ref(bad).is_err(), "{bad}");
    }
    for good in ["k3x9q2m7a1bc", "milestone-tracker"] {
        assert!(validate_app_ref(good).is_ok(), "{good}");
    }
    assert!(validate_commit("abc1234").is_ok());
    assert!(validate_commit("abc12").is_err());
    assert!(validate_commit("zzzzzzzz").is_err());
    assert_eq!(new_request_id().len(), 32);
    assert_ne!(new_request_id(), new_request_id());
}
