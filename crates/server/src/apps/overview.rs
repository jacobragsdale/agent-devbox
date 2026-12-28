//! What an app looks like to its owner: the summary row, the status a fresh chat resumes
//! from, and the plain sentences an agent can repeat to a non-programmer.

use std::collections::HashMap;

use agent_devbox_protocol::{
    AccessScope, AppState, AppStatus, AppSummary, ConfirmationState, ConfirmationView, DraftView,
    ObservedState, ReleaseView, RequestedState, TargetState, PROJECT_BRIEF_PATH,
};
use chrono::{DateTime, Utc};

use crate::api_routes::ApiState;
use crate::apps::app_store_err;
use crate::apps::confirm::{confirmation_view, effective_state};
use crate::apps::releases::release_view;
use crate::apps::save::recover_app_operations;
use crate::apps::store::AppRecord;
use crate::error::ApiError;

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

/// Where a release that was asked for can be opened. What the deployer saw decides which
/// words fit: an address that is asked for but not served yet answers 404.
fn whereabouts(number: u32, at: &TargetState, up: &str, starting: &str, failed: &str) -> String {
    let words = match at.observed {
        ObservedState::Serving => up,
        ObservedState::Failed => failed,
        _ => starting,
    };
    let url = at.url.as_ref().map(|u| format!(" at {u}"));
    let until = at.expires_at.map(|t| format!(" until {}", when(t)));
    let why = (at.observed == ObservedState::Failed)
        .then_some(at.message.as_ref())
        .flatten()
        .map(|m| format!(" ({m})"));
    format!(
        "Release {number} {words}{}{}{}.",
        url.unwrap_or_default(),
        until.unwrap_or_default(),
        why.unwrap_or_default()
    )
}

/// One plain summary and the single most useful next step.
pub fn describe(app: &AppRecord, overview: &ReleaseOverview) -> (String, String) {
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
    summary.push(match &overview.live {
        Some(live) => {
            let [up, starting, failed] = ["is live", "goes live in a moment", "could not go live"];
            whereabouts(live.number, &live.prod, up, starting, failed)
        }
        None => "It has not been released yet.".to_string(),
    });
    for review in &overview.reviews {
        let [up, starting, failed] = [
            "is up for review",
            "is being prepared for review",
            "could not be put up for review",
        ];
        summary.push(whereabouts(
            review.number,
            &review.dev,
            up,
            starting,
            failed,
        ));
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
            "Production went back to release {r}, but the draft did not. Ask whether to keep working on the draft as it is, or to start from release {r} with `agent-devbox restore {commit} --app {slug}`.",
            r = prompt.release,
            slug = app.slug,
        )
    } else if let Some(pending) = overview.pending_confirmations.first() {
        format!(
            "Ask the person who must confirm to open {} and decide: {}",
            pending.url, pending.summary
        )
    } else if is_starting(overview) {
        "Run `agent-devbox status` again in a few seconds, and give out the link once it says that the release is up.".to_string()
    } else if overview.draft_ahead_of_latest_release {
        format!(
            "Ask what to change next. When the person is happy with it: `agent-devbox share <email> --app {slug}` shows it to someone, `agent-devbox publish {slug}` makes it live.",
            slug = app.slug
        )
    } else if overview.live.is_some() && overview.prod_viewers == 0 {
        format!(
            "Only the owner can open the live app. For each other person who should use it, run `agent-devbox share <email> --app {slug}` yourself and give the owner the link it answers with. Otherwise ask what to change next.",
            slug = app.slug
        )
    } else {
        "Ask what to change next.".to_string()
    };
    (summary.join(" "), next)
}

/// A confirmed release that nobody can open yet.
fn is_starting(overview: &ReleaseOverview) -> bool {
    let live = overview.live.iter().map(|r| &r.prod);
    live.chain(overview.reviews.iter().map(|r| &r.dev))
        .any(|t| {
            matches!(
                t.observed,
                ObservedState::Unknown | ObservedState::Progressing
            )
        })
}

/// The status a fresh chat needs to resume an app. Finishes any save that a crash left
/// with its commit already on `draft`.
pub async fn build_app_status(state: &ApiState, app: AppRecord) -> Result<AppStatus, ApiError> {
    let app = recover_app_operations(state, app).await?;
    let overview = release_overview(state, &app).await?;
    let brief = read_brief(state, &app).await;
    let (summary, next_action) = describe(&app, &overview);
    Ok(AppStatus {
        app: app_summary(&app, &overview),
        draft: draft_view(&app, &overview),
        live: overview.live.clone(),
        reviews: overview.reviews.clone(),
        prod_viewers: overview.prod_viewers,
        pending_confirmations: overview.pending_confirmations.clone(),
        preview: crate::apps::preview::current_view(state, &app).await?,
        brief,
        summary,
        next_action,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_is_live_only_once_it_was_seen_serving() {
        let mut at = TargetState {
            requested: RequestedState::Serve,
            observed: ObservedState::Unknown,
            revision: 1,
            url: Some("https://x.apps.example.com/".into()),
            expires_at: None,
            observed_at: None,
            message: None,
        };
        let say =
            |at: &TargetState| whereabouts(2, at, "is live", "goes live", "could not go live");
        assert_eq!(
            say(&at),
            "Release 2 goes live at https://x.apps.example.com/."
        );
        at.observed = ObservedState::Serving;
        assert_eq!(
            say(&at),
            "Release 2 is live at https://x.apps.example.com/."
        );
        at.observed = ObservedState::Failed;
        at.message = Some("no memory".into());
        assert!(say(&at).ends_with(".com/ (no memory)."), "{}", say(&at));
    }

    #[test]
    fn truncation_keeps_whole_characters() {
        assert_eq!(truncate_utf8("h\u{e9}llo", 2), "h");
        assert_eq!(truncate_utf8("hello", 10), "hello");
    }
}
