//! What an app looks like to its owner: the summary row, the status a fresh chat resumes
//! from, and the plain sentences an agent can repeat to a non-programmer.

use std::collections::HashMap;

use agent_devbox_protocol::{
    AccessScope, AppState, AppStatus, AppSummary, ConfirmationState, ConfirmationView, DraftView,
    EditorSessionHolder, HeldVolumeView, ReleaseView, RequestedState, WorkspaceDesiredState,
    PROJECT_BRIEF_PATH,
};
use chrono::{DateTime, Utc};

use crate::api_routes::{map_store_err, ApiState};
use crate::apps::app_store_err;
use crate::apps::confirm::{confirmation_view, effective_state};
use crate::apps::disks::held_view;
use crate::apps::releases::release_view;
use crate::apps::save::recover_app_operations;
use crate::apps::store::AppRecord;
use crate::error::ApiError;
use crate::store::WorkspaceRecord;

/// `PROJECT.md` is cut to this many bytes in a status.
pub const BRIEF_MAX_BYTES: usize = 4 * 1024;

/// Release, review and audience facts shown with an app.
#[derive(Debug, Clone, Default)]
pub struct ReleaseOverview {
    /// The release currently requested in production.
    pub live: Option<ReleaseView>,
    /// Unexpired review deployments, newest first.
    pub reviews: Vec<ReleaseView>,
    pub prod_viewers: u32,
    pub pending_confirmations: Vec<ConfirmationView>,
    pub prod_url: Option<String>,
    /// True when the draft head is in no release.
    pub draft_ahead_of_latest_release: bool,
    /// Release numbers built from each commit, for history.
    pub releases_by_commit: HashMap<String, Vec<u32>>,
}

/// Everything about releases and access that a status or summary shows. Every caller
/// goes through here.
pub async fn release_overview(
    state: &ApiState,
    app: &AppRecord,
) -> Result<ReleaseOverview, ApiError> {
    let now = Utc::now();
    let releases = state
        .apps
        .list_releases(&app.id)
        .await
        .map_err(app_store_err)?;
    let live = releases
        .iter()
        .filter(|r| r.prod.requested == RequestedState::Serve)
        .max_by_key(|r| (r.prod.revision, r.number))
        .map(release_view);
    let mut reviews: Vec<ReleaseView> = releases
        .iter()
        .filter(|r| r.review_live(now))
        .map(release_view)
        .collect();
    reviews.sort_by_key(|r| std::cmp::Reverse(r.number));
    let prod_viewers = state
        .apps
        .list_grants(&app.id)
        .await
        .map_err(app_store_err)?
        .iter()
        .filter(|g| g.scope == AccessScope::Prod && g.is_active(now))
        .count() as u32;
    let pending_confirmations = state
        .apps
        .list_confirmations(&app.id, true)
        .await
        .map_err(app_store_err)?
        .iter()
        .filter(|c| effective_state(c, now) == ConfirmationState::Pending)
        .map(|c| confirmation_view(state, c))
        .collect();
    let mut releases_by_commit: HashMap<String, Vec<u32>> = HashMap::new();
    for r in &releases {
        releases_by_commit
            .entry(r.source_commit.clone())
            .or_default()
            .push(r.number);
    }
    let latest = releases.iter().max_by_key(|r| r.number);
    Ok(ReleaseOverview {
        prod_url: live.as_ref().and_then(|l| l.prod.url.clone()),
        live,
        reviews,
        prod_viewers,
        pending_confirmations,
        draft_ahead_of_latest_release: latest.is_none_or(|r| r.source_commit != app.draft.commit),
        releases_by_commit,
    })
}

pub fn app_summary(app: &AppRecord, overview: &ReleaseOverview) -> AppSummary {
    AppSummary {
        id: app.id.clone(),
        slug: app.slug.clone(),
        name: app.name.clone(),
        purpose: app.purpose.clone(),
        sbu: app.sbu.clone(),
        env_id: app.env_id.clone(),
        owner_id: app.owner_id.clone(),
        owner_upn: app.owner_upn.clone(),
        state: app.state,
        template: app.template.clone(),
        template_version: app.template_version.clone(),
        live_release: overview.live.as_ref().map(|r| r.number),
        prod_url: overview.prod_url.clone(),
        draft_saved_at: Some(app.draft.saved_at),
        created_at: app.created_at,
    }
}

pub fn draft_view(app: &AppRecord, overview: &ReleaseOverview) -> DraftView {
    DraftView {
        commit: app.draft.commit.clone(),
        saved_at: app.draft.saved_at,
        message: app.draft.message.clone(),
        ahead_of_latest_release: overview.draft_ahead_of_latest_release,
    }
}

/// Cuts `text` to at most `max` bytes on a character boundary.
pub fn truncate_utf8(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

async fn read_brief(state: &ApiState, app: &AppRecord) -> Option<String> {
    match state
        .source
        .read_file(app.repo_id, &app.draft.commit, PROJECT_BRIEF_PATH)
        .await
    {
        Ok(Some(bytes)) => {
            let text = String::from_utf8_lossy(&bytes);
            Some(truncate_utf8(&text, BRIEF_MAX_BYTES).to_string())
        }
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(app_id = %app.id, error = %err, "could not read the project brief");
            None
        }
    }
}

fn when(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// One plain summary and the single most useful next step.
pub fn describe(
    app: &AppRecord,
    workspace: Option<&WorkspaceRecord>,
    held: &[HeldVolumeView],
    overview: &ReleaseOverview,
    draft_moved: bool,
    now: DateTime<Utc>,
) -> (String, String) {
    let mut summary = vec![format!(
        "\u{201c}{}\u{201d} was last saved {}.",
        app.name,
        when(app.draft.saved_at)
    )];
    if app.state == AppState::Paused {
        summary.push(match &app.pause_reason {
            Some(reason) => format!("An administrator paused it: {reason}."),
            None => "An administrator paused it.".to_string(),
        });
    }
    match workspace {
        None => summary.push(
            "It has no workspace yet; opening it makes one from the saved draft.".to_string(),
        ),
        Some(ws) if ws.desired_state == WorkspaceDesiredState::Running => {
            summary.push("Its workspace is running.".to_string());
            if draft_moved {
                summary.push(
                    "The saved draft changed outside the workspace (a restore, a rollback or recovery), so the workspace is behind it."
                        .to_string(),
                );
            }
        }
        Some(_) => summary.push("Its workspace is stopped and its disk is kept.".to_string()),
    }
    if let Some(session) = app.live_session(now) {
        summary.push(format!(
            "A chat of {} holds the writer session until {}.",
            session.holder_upn,
            when(session.expires_at)
        ));
    }
    if let Some(first) = held.first() {
        summary.push(format!(
            "{} disk(s) that may hold unsaved work are held; the first is disposed of after {} unless an administrator returns it.",
            held.len(),
            when(first.held_until)
        ));
    }
    summary.push(match (&overview.live, &overview.prod_url) {
        (Some(live), Some(url)) => format!("Release {} is live at {url}.", live.number),
        (Some(live), None) => format!("Release {} is live.", live.number),
        (None, _) => "It has not been released yet.".to_string(),
    });
    for review in &overview.reviews {
        let until = review
            .dev
            .expires_at
            .map(|t| format!(" until {}", when(t)))
            .unwrap_or_default();
        summary.push(match &review.dev.url {
            Some(url) => format!(
                "Release {} is up for review at {url}{until}.",
                review.number
            ),
            None => format!("Release {} is up for review{until}.", review.number),
        });
    }
    if overview.prod_viewers > 0 {
        summary.push(format!(
            "{} viewer grant(s) apply to production.",
            overview.prod_viewers
        ));
    }
    if !overview.pending_confirmations.is_empty() {
        summary.push(format!(
            "{} change(s) wait for confirmation in the browser.",
            overview.pending_confirmations.len()
        ));
    }
    let rollback = app
        .rollback_prompt
        .as_ref()
        .filter(|p| p.draft_commit == app.draft.commit);

    let running = workspace.is_some_and(|ws| ws.desired_state == WorkspaceDesiredState::Running);
    let next = if app.state == AppState::Paused {
        "Ask an administrator why the app was paused before changing it.".to_string()
    } else if let Some(prompt) = rollback {
        let commit = overview
            .releases_by_commit
            .iter()
            .find(|(_, numbers)| numbers.contains(&prompt.release))
            .map(|(commit, _)| commit.clone())
            .unwrap_or_default();
        format!(
            "Production went back to release {r}, but the draft has newer work. Ask whether to keep working on the newer draft, or to start from release {r} with `agent-devbox app restore {slug} {commit}`.",
            r = prompt.release,
            slug = app.slug,
        )
    } else if draft_moved && running {
        format!(
            "Sync the open workspace with the saved draft before editing: `agent-devbox app sync {slug}` (the sync tool). If the workspace has unsaved edits, ask which to keep first.",
            slug = app.slug,
        )
    } else if let Some(pending) = overview.pending_confirmations.first() {
        format!(
            "Ask the person who must confirm to open {} and decide: {}",
            pending.url, pending.summary
        )
    } else if !running || app.live_session(now).is_none() {
        format!(
            "Open it for editing with `agent-devbox app open {}`.",
            app.slug
        )
    } else {
        "Keep editing in the open workspace and save when a change works.".to_string()
    };
    (summary.join(" "), next)
}

/// The status a fresh chat needs to resume an app. Finishes any save that a crash left
/// with its commit already on `draft`.
pub async fn build_app_status(state: &ApiState, app: AppRecord) -> Result<AppStatus, ApiError> {
    let app = recover_app_operations(state, app).await?;
    let now = Utc::now();
    let workspace = state
        .store
        .get_app_workspace(&app.id)
        .await
        .map_err(map_store_err)?;
    let held: Vec<HeldVolumeView> = state
        .store
        .list_held_workspaces(Some(&app.id))
        .await
        .map_err(map_store_err)?
        .iter()
        .filter_map(held_view)
        .collect();
    let overview = release_overview(state, &app).await?;
    let brief = read_brief(state, &app).await;
    let draft_moved = state
        .apps
        .get_control_flag(&crate::apps::save::sync_flag(&app.id))
        .await
        .map_err(app_store_err)?
        .is_some();
    let (summary, next_action) =
        describe(&app, workspace.as_ref(), &held, &overview, draft_moved, now);
    let workspace_view = match &workspace {
        Some(ws) => Some(state.build_workspace_view(ws).await?),
        None => None,
    };
    Ok(AppStatus {
        app: app_summary(&app, &overview),
        draft: draft_view(&app, &overview),
        disk_state: workspace.as_ref().and_then(|ws| ws.disk_state),
        workspace: workspace_view,
        editor_session: app.live_session(now).map(|s| {
            let view = s.view();
            EditorSessionHolder {
                holder_upn: view.holder_upn,
                expires_at: view.expires_at,
            }
        }),
        held,
        live: overview.live.clone(),
        reviews: overview.reviews.clone(),
        prod_viewers: overview.prod_viewers,
        pending_confirmations: overview.pending_confirmations.clone(),
        brief,
        summary,
        next_action,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_whole_characters() {
        assert_eq!(truncate_utf8("h\u{e9}llo", 2), "h");
        assert_eq!(truncate_utf8("hello", 10), "hello");
    }
}
