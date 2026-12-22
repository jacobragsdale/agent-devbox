//! The periodic pass: build tracking, review expiry, confirmation expiry, and retrying
//! `main`.

use std::collections::HashMap;
use std::time::Duration;

use agent_devbox_protocol::{BuildStatus, ObservedState, RequestedState};
use chrono::{DateTime, Utc};

use crate::api_routes::ApiState;
use crate::apps::releases::{publish_live, track_build};
use crate::apps::store::AppRecord;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AppsTickReport {
    pub builds_checked: usize,
    pub reviews_stopped: usize,
    pub confirmations_expired: u32,
}

pub async fn apps_tick(state: &ApiState, now: DateTime<Utc>) -> AppsTickReport {
    let mut report = AppsTickReport::default();
    let apps: HashMap<String, AppRecord> = match state.apps.list_apps().await {
        Ok(apps) => apps.into_iter().map(|a| (a.id.clone(), a)).collect(),
        Err(err) => {
            tracing::error!(error = %err, "apps pass could not list apps");
            return report;
        }
    };
    match state.apps.list_all_releases().await {
        Ok(releases) => {
            for r in releases {
                let Some(app) = apps.get(&r.app_id) else {
                    continue;
                };
                if matches!(
                    r.build,
                    BuildStatus::Pending | BuildStatus::Dispatched | BuildStatus::Running
                ) {
                    report.builds_checked += 1;
                    track_build(state, app.repo_id, r.clone()).await;
                }
                if r.prod.requested == RequestedState::Serve
                    && r.prod.observed == ObservedState::Serving
                    && r.prod_published_revision != Some(r.prod.revision)
                {
                    publish_live(state, app, &r).await;
                }
            }
        }
        Err(err) => tracing::error!(error = %err, "apps pass could not list releases"),
    }
    match state.apps.stop_expired_reviews(now).await {
        Ok(stopped) => {
            report.reviews_stopped = stopped.len();
            for r in &stopped {
                tracing::info!(app_id = %r.app_id, number = r.number, "review expired");
            }
        }
        Err(err) => tracing::error!(error = %err, "could not stop expired reviews"),
    }
    match state.apps.expire_confirmations(now).await {
        Ok(n) => report.confirmations_expired = n,
        Err(err) => tracing::error!(error = %err, "could not expire confirmations"),
    }
    report
}

/// Runs [`apps_tick`] every `period`, for as long as the process lives.
pub fn spawn(state: ApiState, period: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let report = apps_tick(&state, Utc::now()).await;
            if report != AppsTickReport::default() {
                tracing::debug!(?report, "apps pass");
            }
        }
    })
}
