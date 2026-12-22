//! One source read or save in flight per app, in this process. Each one holds a whole
//! project in memory and makes several source-host calls; a client looping on them must not
//! multiply that. With several API replicas the bound is one per app per replica, and the
//! draft's compare-and-swap still keeps concurrent saves correct.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use agent_devbox_protocol::ErrorCode;
use serde_json::json;

use crate::error::ApiError;

/// `details.reason` of the refusal. Not in the protocol's `reasons` yet.
pub const APP_BUSY_REASON: &str = agent_devbox_protocol::reasons::APP_BUSY;

fn busy() -> &'static Mutex<HashSet<String>> {
    static BUSY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Held while the read or save runs; released on drop, panics included.
#[derive(Debug)]
pub struct AppIoGuard {
    app_id: String,
}

impl Drop for AppIoGuard {
    fn drop(&mut self) {
        busy()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.app_id);
    }
}

/// Refuses with 409 while another source read or save of `app_id` runs.
pub fn try_lock(app_id: &str) -> Result<AppIoGuard, ApiError> {
    let fresh = busy()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(app_id.to_string());
    if !fresh {
        return Err(ApiError::new(
            ErrorCode::Conflict,
            "another source read or save of this app is in progress",
        )
        .with_hint("Wait for it to finish, then try again.")
        .with_details(json!({ "reason": APP_BUSY_REASON })));
    }
    Ok(AppIoGuard {
        app_id: app_id.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_at_a_time_per_app() {
        let first = try_lock("io-lock-test-a").unwrap();
        let err = try_lock("io-lock-test-a").unwrap_err();
        assert_eq!(err.status(), axum::http::StatusCode::CONFLICT);
        let other = try_lock("io-lock-test-b").unwrap();
        drop(first);
        let again = try_lock("io-lock-test-a").unwrap();
        drop((other, again));
    }
}
