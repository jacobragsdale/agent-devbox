//! `admin reconcile`: brings PostgreSQL back in line with the source host and what the
//! deployers observe, typically after restoring a backup.
//!
//! Recovery rediscovers facts (apps, saved work, what runs) but never authority: a
//! rediscovered app has no viewers, and with `after_restore` every grant is suspended and
//! every outstanding confirmation is invalidated until its owner confirms again.

use std::collections::HashMap;

use agent_devbox_protocol::{
    stamps, AppState, BuildStatus, ObservedState, ReconcileReport, RequestedState, Target,
    DRAFT_BRANCH,
};
use agent_devbox_source::CommitInfo;
use chrono::Utc;
use serde_json::json;

use crate::api_routes::ApiState;
use crate::apps::release_store::{
    review_host, PauseInfo, ReleaseRecord, TargetRecord, RESTORE_PENDING,
};
use crate::apps::save::{digest_of_files, read_commit_files};
use crate::apps::store::{
    op_kinds, slug_reservation_key, AppRecord, DraftPointer, NewOperation, DATA_MODE_SYNTHETIC,
};
use crate::apps::web::random_lower_alnum;
use crate::apps::{access, app_store_err, source_err};
use crate::auth::{CallerIdentity, DirectoryError};
use crate::error::ApiError;
use crate::store::StoreError;

/// Enough first-parent history to reach any app's first commit.
const HISTORY_LIMIT: usize = 100_000;
const RECONCILE_ACTOR: &str = "system:reconcile";

/// `Create <name> from template <id> <version>`, the message of every app's first commit.
fn parse_create_message(message: &str) -> Option<(String, String, String)> {
    let rest = message.lines().next()?.strip_prefix("Create ")?;
    let (rest, version) = rest.rsplit_once(' ')?;
    let (rest, id) = rest.rsplit_once(' ')?;
    let name = rest.strip_suffix(" from template")?;
    Some((name.to_string(), id.to_string(), version.to_string()))
}

pub async fn reconcile(
    state: &ApiState,
    caller: &CallerIdentity,
    after_restore: bool,
) -> Result<ReconcileReport, ApiError> {
    let mut report = ReconcileReport::default();
    // Set by `restore.sh`: a restored database always gets the after-restore pass.
    let restore_pending = state
        .apps
        .get_control_flag(RESTORE_PENDING)
        .await
        .map_err(app_store_err)?;
    let after_restore = after_restore || restore_pending.is_some();
    rediscover_apps(state, &mut report).await?;
    advance_drafts(state, &mut report).await?;
    rediscover_releases(state, &mut report).await?;
    adopt_later_pauses(state, &mut report).await?;
    if after_restore {
        let now = Utc::now();
        let slugs: HashMap<String, AppRecord> = state
            .apps
            .list_apps()
            .await
            .map_err(app_store_err)?
            .into_iter()
            .map(|a| (a.id.clone(), a))
            .collect();
        let (superseded, grants) = state
            .apps
            .invalidate_authority(
                now,
                "restored from a backup; the owner must confirm it again",
            )
            .await
            .map_err(app_store_err)?;
        report.grants_unproven = grants
            .iter()
            .map(|g| match slugs.get(&g.app_id) {
                Some(app) => format!(
                    "{}: {} on {}",
                    app.slug,
                    g.display_name,
                    access::scope_words(state, app, g.scope)
                ),
                None => format!("{}: {}", g.app_id, g.display_name),
            })
            .collect();
        report.confirmations_invalidated = superseded;
        report.notes.push(
            "every grant is suspended until its owner adds it again and the confirmations complete"
                .into(),
        );
        // Cleared only now: a pass that failed above leaves the restore pending.
        if restore_pending.is_some() {
            state
                .apps
                .clear_control_flag(RESTORE_PENDING)
                .await
                .map_err(app_store_err)?;
            report
                .notes
                .push("the restore is reconciled; access and confirmations work again".into());
        }
    }
    state
        .record_audit(
            &caller.principal_id,
            &caller.upn,
            None,
            "app.admin.reconcile",
            true,
            json!({
                "after_restore": after_restore,
                "restore_pending": restore_pending,
                "apps_rediscovered": report.apps_rediscovered,
                "drafts_advanced": report.drafts_advanced,
                "releases_rediscovered": report.releases_rediscovered,
                "grants_unproven": report.grants_unproven.len(),
                "confirmations_invalidated": report.confirmations_invalidated,
            }),
        )
        .await;
    Ok(report)
}

/// (a) Stamped repositories the database does not know become apps again. The owner is
/// the author of the newest saved commit; when the directory cannot resolve them, the app
/// comes back paused and nobody can view it.
async fn rediscover_apps(state: &ApiState, report: &mut ReconcileReport) -> Result<(), ApiError> {
    let repos = state.source.list_app_repos().await.map_err(source_err)?;
    for repo in repos {
        let Some(app_id) = repo.properties.get(stamps::REPO_APP_ID).cloned() else {
            continue;
        };
        if state
            .apps
            .get_app(&app_id)
            .await
            .map_err(app_store_err)?
            .is_some()
        {
            continue;
        }
        let commits = state
            .source
            .list_commits(repo.id, DRAFT_BRANCH, HISTORY_LIMIT)
            .await
            .map_err(source_err)?;
        let (Some(head), Some(first)) = (commits.first(), commits.last()) else {
            report.notes.push(format!(
                "repository {} is stamped with app {app_id} but has no saved draft; left alone",
                repo.full_name
            ));
            continue;
        };
        let slug = repo
            .properties
            .get(stamps::REPO_SLUG)
            .cloned()
            .unwrap_or_else(|| app_id.clone());
        let (name, template, version) = parse_create_message(&first.message)
            .unwrap_or_else(|| (slug.clone(), "unknown".into(), "unknown".into()));
        let email = head.author.email.clone();
        let (owner_id, owner_upn, owner_name, app_state, pause_reason) =
            match state.directory.lookup_by_upn(&email).await {
                Ok(owner) if owner.enabled => (
                    owner.principal_id,
                    owner.upn,
                    owner.display_name,
                    AppState::Active,
                    None,
                ),
                Ok(_) | Err(DirectoryError::NotFound(_)) => (
                    format!("unresolved:{email}"),
                    email.clone(),
                    head.author.name.clone(),
                    AppState::Paused,
                    Some(format!(
                        "rediscovered after a restore; owner {email} is not in the directory"
                    )),
                ),
                Err(err) => {
                    report.notes.push(format!(
                    "app {slug}: owner {email} could not be looked up ({err}); run reconcile again"
                ));
                    continue;
                }
            };
        let files = read_commit_files(state, repo.id, &head.id).await?;
        let installed = state.templates.get(&template, &version);
        // Without its template the server cannot tell which files are frozen: the app
        // stays paused and its saves are refused until the template is installed.
        let (app_state, pause_reason) = match (&installed, app_state, pause_reason) {
            (None, _, reason) => (
                AppState::Paused,
                Some(match reason {
                    Some(reason) => format!(
                        "{reason}; its template {template} {version} is unknown on this server"
                    ),
                    None => format!(
                        "rediscovered after a restore; its template {template} {version} is unknown on this server, so saves are refused until it is installed"
                    ),
                }),
            ),
            (Some(_), state, reason) => (state, reason),
        };
        let frozen_paths = installed.map(|t| t.frozen_paths()).unwrap_or_default();
        let now = Utc::now();
        let app = AppRecord {
            id: app_id.clone(),
            slug: slug.clone(),
            name,
            purpose: String::new(),
            // Not on the repository: an administrator sets them before the app is opened.
            sbu: String::new(),
            env_id: String::new(),
            owner_id,
            owner_upn,
            owner_name,
            state: app_state,
            paused_by_upn: pause_reason.as_ref().map(|_| "reconcile".to_string()),
            paused_at: pause_reason.as_ref().map(|_| now),
            pause_reason,
            rollback_prompt: None,
            data_mode: DATA_MODE_SYNTHETIC.into(),
            repo_id: repo.id,
            repo_full_name: repo.full_name.clone(),
            template,
            template_version: version,
            frozen_paths,
            initial_commit: first.id.clone(),
            draft: pointer(head, digest_of_files(&files)),
            editor_session: None,
            access_revision: 0,
            dev_revision: 0,
            prod_revision: 0,
            created_at: first.timestamp,
            updated_at: now,
        };
        let op = match state
            .apps
            .begin_operation(NewOperation {
                actor_id: RECONCILE_ACTOR.into(),
                kind: op_kinds::APP_REDISCOVER.into(),
                request_id: format!("rediscover-{app_id}"),
                app_id: Some(app_id.clone()),
                unique_key: Some(slug_reservation_key(&slug)),
                input: json!({ "repo_id": repo.id }),
            })
            .await
        {
            Ok((op, _)) => op,
            Err(StoreError::Conflict(_)) => {
                report.notes.push(format!(
                    "app {app_id}: its slug `{slug}` belongs to another app; left alone"
                ));
                continue;
            }
            Err(err) => return Err(app_store_err(err)),
        };
        let inserted = state
            .apps
            .insert_app(
                app,
                &op.id,
                json!({ "app_id": app_id, "rediscovered": true }),
            )
            .await
            .map_err(app_store_err)?;
        if inserted.state == AppState::Paused {
            report.notes.push(format!(
                "app {slug} came back paused: {}",
                inserted.pause_reason.as_deref().unwrap_or("see the app")
            ));
        }
        report.notes.push(format!(
            "app {slug}: environment and SBU are not stored on the repository; set them before it is opened"
        ));
        report.apps_rediscovered.push(slug);
    }
    Ok(())
}

fn pointer(commit: &CommitInfo, tree_digest: String) -> DraftPointer {
    DraftPointer {
        commit: commit.id.clone(),
        tree_digest,
        saved_at: commit.timestamp,
        message: Some(commit.message.clone()),
    }
}

/// (b) Saved work newer than the database: the draft pointer moves forward, never back.
async fn advance_drafts(state: &ApiState, report: &mut ReconcileReport) -> Result<(), ApiError> {
    for app in state.apps.list_apps().await.map_err(app_store_err)? {
        let head = match state.source.read_ref(app.repo_id, DRAFT_BRANCH).await {
            Ok(Some(head)) => head,
            Ok(None) => continue,
            Err(err) => {
                report
                    .notes
                    .push(format!("app {}: draft unreadable ({err})", app.slug));
                continue;
            }
        };
        if head == app.draft.commit {
            continue;
        }
        let commits = state
            .source
            .list_commits(app.repo_id, DRAFT_BRANCH, HISTORY_LIMIT)
            .await
            .map_err(source_err)?;
        if !commits.iter().any(|c| c.id == app.draft.commit) {
            report.notes.push(format!(
                "app {}: the saved draft does not descend from the recorded one; left as is",
                app.slug
            ));
            continue;
        }
        let Some(newest) = commits.first() else {
            continue;
        };
        let files = read_commit_files(state, app.repo_id, &newest.id).await?;
        match state
            .apps
            .advance_draft(
                &app.id,
                &app.draft.commit,
                pointer(newest, digest_of_files(&files)),
                None,
            )
            .await
        {
            Ok(_) => {
                crate::apps::save::mark_draft_moved(state, &app.id).await;
                report.drafts_advanced.push(app.slug.clone());
            }
            Err(StoreError::Conflict(_)) => report
                .notes
                .push(format!("app {}: draft moved during reconcile", app.slug)),
            Err(err) => return Err(app_store_err(err)),
        }
    }
    Ok(())
}

/// (c) Serving deployments the database has no record of become releases, so the
/// deployers are never told to run something older than what they stamped. On prod the
/// newest serving release becomes the requested one; a rediscovered review is stopped.
async fn rediscover_releases(
    state: &ApiState,
    report: &mut ReconcileReport,
) -> Result<(), ApiError> {
    for target in [Target::Dev, Target::Prod] {
        let Some((observed, received_at)) = state
            .apps
            .get_observed_report(target)
            .await
            .map_err(app_store_err)?
        else {
            continue;
        };
        let serving: Vec<_> = observed
            .deployments
            .iter()
            .filter(|d| d.state == ObservedState::Serving)
            .collect();
        // Per app, the newest serving deployment by (revision, release number).
        let mut winners: HashMap<&str, (u64, u32)> = HashMap::new();
        for d in &serving {
            let key = (d.revision, d.release_number);
            let entry = winners.entry(d.app_id.as_str()).or_insert(key);
            if key > *entry {
                *entry = key;
            }
        }
        for d in serving {
            let Some(app) = state.apps.get_app(&d.app_id).await.map_err(app_store_err)? else {
                report.notes.push(format!(
                    "{} deployer runs release {} of unknown app {}",
                    target.as_str(),
                    d.release_number,
                    d.app_id
                ));
                continue;
            };
            let winner = winners.get(d.app_id.as_str()) == Some(&(d.revision, d.release_number));
            let prod_host = state.app_settings.prod_host(&app.slug);
            match state
                .apps
                .get_release(&app.id, d.release_number)
                .await
                .map_err(app_store_err)?
            {
                Some(known) if known.release_id != d.release_id => {
                    report.notes.push(format!(
                        "app {}: release {} on {} has a different release ID than recorded; left alone",
                        app.slug,
                        d.release_number,
                        target.as_str()
                    ));
                }
                Some(known) => {
                    let adopt = target == Target::Prod
                        && winner
                        && (known.prod.requested != RequestedState::Serve
                            || known.prod.revision < d.revision);
                    if adopt {
                        let host = prod_host.clone().unwrap_or_default();
                        state
                            .apps
                            .adopt_prod_release(&app.id, known.number, d.revision, &host)
                            .await
                            .map_err(app_store_err)?;
                        report.releases_rediscovered.push(format!(
                            "{} release {} live on prod",
                            app.slug, known.number
                        ));
                    }
                }
                None => {
                    let now = Utc::now();
                    let mut dev = TargetRecord::none();
                    let mut prod = TargetRecord::none();
                    match target {
                        Target::Dev => {
                            dev = TargetRecord {
                                requested: RequestedState::Stopped,
                                observed: d.state,
                                revision: d.revision,
                                observed_revision: Some(d.revision),
                                observed_at: Some(received_at),
                                host: state.app_settings.apps_dev_domain.as_deref().map(|domain| {
                                    review_host(
                                        &app.slug,
                                        d.release_number,
                                        &random_lower_alnum(6),
                                        domain,
                                    )
                                }),
                                ..TargetRecord::none()
                            };
                        }
                        Target::Prod => {
                            prod = TargetRecord {
                                requested: if winner {
                                    RequestedState::Serve
                                } else {
                                    RequestedState::Stopped
                                },
                                observed: d.state,
                                revision: d.revision,
                                observed_revision: Some(d.revision),
                                observed_at: Some(received_at),
                                host: prod_host.clone(),
                                ..TargetRecord::none()
                            };
                        }
                    }
                    let record = ReleaseRecord {
                        app_id: app.id.clone(),
                        number: d.release_number,
                        release_id: d.release_id.clone(),
                        source_commit: d.source_commit.clone(),
                        template_version: app.template_version.clone(),
                        build: if d.image_digest.is_some() {
                            BuildStatus::Built
                        } else {
                            BuildStatus::Failed
                        },
                        build_message: Some(format!(
                            "recorded by reconcile from what the {} deployer runs",
                            target.as_str()
                        )),
                        build_run_id: None,
                        build_run_attempt: None,
                        build_artifact_name: None,
                        build_url: None,
                        build_run_state: None,
                        build_pipeline_commit: None,
                        image_digest: d.image_digest.clone(),
                        evidence: None,
                        dev,
                        prod,
                        prod_rollback: false,
                        dev_served_at: (target == Target::Dev).then_some(received_at),
                        prod_last_healthy_at: (target == Target::Prod).then_some(received_at),
                        prod_published_revision: None,
                        owner_confirmed_by: None,
                        owner_confirmed_by_upn: None,
                        owner_confirmed_at: None,
                        created_by: RECONCILE_ACTOR.into(),
                        created_by_upn: "reconcile".into(),
                        created_at: now,
                        updated_at: now,
                        rediscovered: true,
                    };
                    if state
                        .apps
                        .insert_rediscovered_release(record)
                        .await
                        .map_err(app_store_err)?
                    {
                        report.releases_rediscovered.push(format!(
                            "{} release {} on {}",
                            app.slug,
                            d.release_number,
                            target.as_str()
                        ));
                        if target == Target::Dev {
                            report.notes.push(format!(
                                "{} release {}: its review is stopped; deploy it again to review it",
                                app.slug, d.release_number
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// A pause made after the dump survives the restore: prod reports a known release as
/// stopped at a revision above the restored request, which only a later pause (or a later
/// switch) produces. The app is paused at least at that revision, so the deployer accepts
/// the next desired list and nobody regains access to it.
async fn adopt_later_pauses(
    state: &ApiState,
    report: &mut ReconcileReport,
) -> Result<(), ApiError> {
    let Some((observed, _)) = state
        .apps
        .get_observed_report(Target::Prod)
        .await
        .map_err(app_store_err)?
    else {
        return Ok(());
    };
    for d in observed
        .deployments
        .iter()
        .filter(|d| d.state == ObservedState::Stopped)
    {
        let Some(app) = state.apps.get_app(&d.app_id).await.map_err(app_store_err)? else {
            continue;
        };
        let Some(known) = state
            .apps
            .get_release(&app.id, d.release_number)
            .await
            .map_err(app_store_err)?
            .filter(|r| r.release_id == d.release_id)
        else {
            continue;
        };
        if known.prod.requested != RequestedState::Serve || d.revision <= known.prod.revision {
            continue;
        }
        if app.state == AppState::Active {
            state
                .apps
                .set_app_paused(
                    &app.id,
                    Some(PauseInfo {
                        reason: format!(
                            "production was stopped at revision {} after the backup was taken; resume it if that pause is no longer wanted",
                            d.revision
                        ),
                        actor_upn: "reconcile".into(),
                    }),
                    Utc::now(),
                )
                .await
                .map_err(app_store_err)?;
        }
        state
            .apps
            .raise_prod_revision(&app.id, d.revision)
            .await
            .map_err(app_store_err)?;
        report.notes.push(format!(
            "app {} is paused: production reports release {} stopped at revision {}, newer than the backup",
            app.slug, d.release_number, d.revision
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_commit_messages_parse() {
        assert_eq!(
            parse_create_message("Create A from template B from template mini 1.0.0"),
            Some(("A from template B".into(), "mini".into(), "1.0.0".into()))
        );
        assert_eq!(parse_create_message("Save"), None);
    }
}
