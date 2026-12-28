//! One source read or save in flight per app, in this process. Each one holds a whole
//! project in memory and makes several source-host calls, so a client looping on them must
//! not multiply that. A few wait for their turn: two computers that push in the same moment
//! must both hear what became of their save. With several API replicas the bound is one per
//! app per replica, and the draft's compare-and-swap still keeps concurrent saves correct.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use agent_devbox_protocol::{reasons, ErrorCode};
use serde_json::json;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::error::ApiError;

/// Shorter than any client's own time limit.
const PATIENCE: Duration = Duration::from_secs(10);
const MAX_WAITING: usize = 3;

type Locks = std::sync::Mutex<HashMap<String, Weak<Mutex<()>>>>;

fn lock_of(app_id: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Locks> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Locks::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(known) = locks.get(app_id).and_then(Weak::upgrade) {
        return known;
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let new = Arc::new(Mutex::new(()));
    locks.insert(app_id.to_string(), Arc::downgrade(&new));
    new
}

/// Waits until no other source read or save of `app_id` runs. Refuses with 409 when that
/// takes too long, or when others already wait. Hold the result for as long as yours runs.
pub async fn lock(app_id: &str) -> Result<OwnedMutexGuard<()>, ApiError> {
    lock_within(app_id, PATIENCE).await
}

async fn lock_within(app_id: &str, patience: Duration) -> Result<OwnedMutexGuard<()>, ApiError> {
    let lock = lock_of(app_id);
    let busy = || {
        ApiError::new(
            ErrorCode::Conflict,
            "another source read or save of this app is in progress",
        )
        .with_hint("Wait for it to finish, then try again.")
        .with_details(json!({ "reason": reasons::APP_BUSY }))
    };
    // The one that runs, those that wait, and this one hold it.
    if Arc::strong_count(&lock) > MAX_WAITING + 1 {
        return Err(busy());
    }
    tokio::time::timeout(patience, lock.lock_owned())
        .await
        .map_err(|_| busy())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(20);

    #[tokio::test]
    async fn one_at_a_time_per_app_and_a_few_wait() {
        let first = lock("io-lock-test-a").await.unwrap();
        let err = lock_within("io-lock-test-a", SHORT).await.unwrap_err();
        assert_eq!(err.status(), axum::http::StatusCode::CONFLICT);
        lock_within("io-lock-test-b", SHORT).await.unwrap();

        let waiting: Vec<_> = (0..MAX_WAITING)
            .map(|_| tokio::spawn(lock("io-lock-test-a")))
            .collect();
        tokio::time::sleep(SHORT).await;
        // One more than may wait is told at once.
        let refused = tokio::time::timeout(SHORT, lock("io-lock-test-a")).await;
        assert!(refused.expect("no wait").is_err());
        drop(first);
        for one in waiting {
            one.await.unwrap().unwrap();
        }
        lock_within("io-lock-test-a", SHORT).await.unwrap();
    }
}
