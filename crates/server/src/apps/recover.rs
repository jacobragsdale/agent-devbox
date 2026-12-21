//! `admin reconcile`: brings PostgreSQL back in line with the source host and what the
//! deployers observe, typically after restoring a backup.
//!
//! Recovery rediscovers facts (apps, saved work, what runs) but never authority: a
//! rediscovered app has no viewers, and with `after_restore` every grant is suspended and
//! every outstanding confirmation is invalidated until its owner confirms again.

use std::collections::{BTreeMap, HashMap};

use agent_devbox_protocol::{
    reasons, stamps, AppState, BuildStatus, ObservedDeployment, ObservedState, ReconcileReport,
    RequestedState, Target, DRAFT_BRANCH,
};
use agent_devbox_source::{CommitInfo, RepoRef};
use chrono::{DateTime, Utc};
use serde_json::json;

use crate::api_routes::{map_store_err, ApiState};
use crate::apps::disks::hold_deadline;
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

/// One reconcile. A source host failure about one app becomes a note and the pass goes on;
/// one worth retrying keeps a restore pending.
struct Pass<'a> {
    state: &'a ApiState,
    report: ReconcileReport,
    retry: bool,
}

impl Pass<'_> {
    fn note(&mut self, note: impl Into<String>) {
        self.report.notes.push(note.into());
    }

    fn app_failed(&mut self, what: &str, err: &ApiError) {
        let retryable = err
            .details
            .as_ref()
            .and_then(|d| d["retryable"].as_bool())
            .unwrap_or(true);
        self.retry |= retryable;
        self.note(format!(
            "{what}: {}{}",
            err.message,
            if retryable {
                "; run reconcile again"
            } else {
                ""
            }
        ));
    }
}

/// After a restore the stored reports are as old as the dump; what runs now is known only
/// from a report sent since. The deployers can run: they refuse the older requests of a
/// restored database.
async fn ensure_deployers_reported(state: &ApiState, since: DateTime<Utc>) -> Result<(), ApiError> {
    for (target, token) in [
        (Target::Dev, &state.app_settings.deployer_token_dev),
        (Target::Prod, &state.app_settings.deployer_token_prod),
    ] {
        if token.is_none() {
            continue;
        }
        let reported = state
            .apps
            .get_observed_report(target)
            .await
            .map_err(app_store_err)?
            .is_some_and(|(_, received_at)| received_at > since);
        if !reported {
            return Err(ApiError::conflict(format!(
                "the {} deployer has not reported since the restore",
                target.as_str()
            ))
            .with_details(json!({ "reason": reasons::DEPLOYER_NOT_REPORTED }))
            .with_hint(
                "Start the deployer, wait for one pass, then reconcile again. If its cluster is gone, remove its token from the API's configuration.",
            ));
        }
    }
    Ok(())
}

pub async fn reconcile(
    state: &ApiState,
    caller: &CallerIdentity,
    after_restore: bool,
) -> Result<ReconcileReport, ApiError> {
    // Set by `restore.sh`: a restored database always gets the after-restore pass.
    let restore_pending = state
        .apps
        .get_control_flag(RESTORE_PENDING)
        .await
        .map_err(app_store_err)?;
    if let Some(since) = restore_pending {
        ensure_deployers_reported(state, since).await?;
    }
    let after_restore = after_restore || restore_pending.is_some();
    let mut pass = Pass {
        state,
        report: ReconcileReport::default(),
        retry: false,
    };
    pass.rediscover_apps().await?;
    pass.advance_drafts().await?;
    for target in [Target::Prod, Target::Dev] {
        pass.adopt_observed(target).await?;
    }
    let Pass {
        mut report, retry, ..
    } = pass;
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
        // A disk held in the dump may have been returned to its owner since.
        for ws in state
            .store
            .list_held_workspaces(None)
            .await
            .map_err(map_store_err)?
        {
            let until = hold_deadline(now);
            if ws.held_until.is_some_and(|held| held < until) {
                state
                    .store
                    .extend_hold(&ws.id, until)
                    .await
                    .map_err(map_store_err)?;
            }
        }
        // Cleared only now: a pass that failed above leaves the restore pending.
        if restore_pending.is_some() && retry {
            report.notes.push(
                "the restore stays pending until a reconcile reaches every app; run it again"
                    .into(),
            );
        } else if restore_pending.is_some() {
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

fn pointer(commit: &CommitInfo, tree_digest: String) -> DraftPointer {
    DraftPointer {
        commit: commit.id.clone(),
        tree_digest,
        saved_at: commit.timestamp,
        message: Some(commit.message.clone()),
    }
}

impl Pass<'_> {
    /// (a) Stamped repositories the database does not know become apps again. The owner is
    /// the author of the newest saved commit; when the directory cannot resolve them, the
    /// app comes back paused and nobody can view it.
    async fn rediscover_apps(&mut self) -> Result<(), ApiError> {
        let repos = self
            .state
            .source
            .list_app_repos()
            .await
            .map_err(source_err)?;
        for repo in repos {
            let Some(app_id) = repo.properties.get(stamps::REPO_APP_ID).cloned() else {
                continue;
            };
            let known = self
                .state
                .apps
                .get_app(&app_id)
                .await
                .map_err(app_store_err)?;
            if known.is_none() {
                if let Err(err) = self.rediscover_app(&app_id, &repo).await {
                    self.app_failed(
                        &format!("repository {} was not adopted", repo.full_name),
                        &err,
                    );
                }
            }
        }
        Ok(())
    }

    async fn rediscover_app(&mut self, app_id: &str, repo: &RepoRef) -> Result<(), ApiError> {
        let state = self.state;
        let commits = state
            .source
            .list_commits(repo.id, DRAFT_BRANCH, HISTORY_LIMIT)
            .await
            .map_err(source_err)?;
        let (Some(head), Some(first)) = (commits.first(), commits.last()) else {
            self.note(format!(
                "repository {} is stamped with app {app_id} but has no saved draft; left alone",
                repo.full_name
            ));
            return Ok(());
        };
        let slug = repo
            .properties
            .get(stamps::REPO_SLUG)
            .cloned()
            .unwrap_or_else(|| app_id.to_string());
        let (name, template, version) = parse_create_message(&first.message)
            .unwrap_or_else(|| (slug.clone(), "unknown".into(), "unknown".into()));
        // Why the app comes back paused, if it does.
        let mut paused = Vec::new();
        let author = &head.author;
        let (owner_id, owner_upn, owner_name) =
            match access::person_by_name(state, &author.email).await {
                Ok(owner) if owner.enabled => (owner.principal_id, owner.upn, owner.display_name),
                Ok(_) | Err(DirectoryError::NotFound(_)) => {
                    paused.push(format!("owner {} is not in the directory", author.email));
                    (
                        format!("unresolved:{}", author.email),
                        author.email.clone(),
                        author.name.clone(),
                    )
                }
                Err(err) => return Err(err.into()),
            };
        // The environment decides the app's network and who may open it.
        let env_id = repo
            .properties
            .get(stamps::REPO_ENV_ID)
            .cloned()
            .unwrap_or_default();
        let sbu = match state.catalog.get(&env_id) {
            Some(env) => env.sbu.clone(),
            None => {
                paused.push(format!("its environment `{env_id}` is not in the catalog"));
                String::new()
            }
        };
        // Without its template the server cannot tell which files are frozen.
        let frozen_paths = match state.templates.get(&template, &version) {
            Some(installed) => installed.frozen_paths(),
            None => {
                paused.push(format!(
                    "its template {template} {version} is unknown on this server, so saves are refused until it is installed"
                ));
                Vec::new()
            }
        };
        let files = read_commit_files(state, repo.id, &head.id).await?;
        let now = Utc::now();
        let pause_reason = (!paused.is_empty())
            .then(|| format!("rediscovered after a restore; {}", paused.join("; ")));
        let app = AppRecord {
            id: app_id.to_string(),
            slug: slug.clone(),
            name,
            purpose: String::new(),
            sbu,
            env_id,
            owner_id,
            owner_upn,
            owner_name,
            state: if pause_reason.is_some() {
                AppState::Paused
            } else {
                AppState::Active
            },
            paused_by_upn: pause_reason.as_ref().map(|_| "reconcile".to_string()),
            paused_at: pause_reason.as_ref().map(|_| now),
            pause_reason: pause_reason.clone(),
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
                app_id: Some(app_id.to_string()),
                unique_key: Some(slug_reservation_key(&slug)),
                input: json!({ "repo_id": repo.id }),
            })
            .await
        {
            Ok((op, _)) => op,
            Err(StoreError::Conflict(_)) => {
                self.note(format!(
                    "app {app_id}: its slug `{slug}` belongs to another app; left alone"
                ));
                return Ok(());
            }
            Err(err) => return Err(app_store_err(err)),
        };
        state
            .apps
            .insert_app(
                app,
                &op.id,
                json!({ "app_id": app_id, "rediscovered": true }),
            )
            .await
            .map_err(app_store_err)?;
        if let Some(reason) = pause_reason {
            self.note(format!("app {slug} came back paused: {reason}"));
        }
        self.report.apps_rediscovered.push(slug);
        Ok(())
    }

    /// (b) Saved work newer than the database: the draft pointer moves forward, never back.
    async fn advance_drafts(&mut self) -> Result<(), ApiError> {
        for app in self.state.apps.list_apps().await.map_err(app_store_err)? {
            if let Err(err) = self.advance_draft(&app).await {
                self.app_failed(&format!("app {}: draft not checked", app.slug), &err);
            }
        }
        Ok(())
    }

    async fn advance_draft(&mut self, app: &AppRecord) -> Result<(), ApiError> {
        let state = self.state;
        let head = state
            .source
            .read_ref(app.repo_id, DRAFT_BRANCH)
            .await
            .map_err(source_err)?;
        if head.is_none_or(|head| head == app.draft.commit) {
            return Ok(());
        }
        let commits = state
            .source
            .list_commits(app.repo_id, DRAFT_BRANCH, HISTORY_LIMIT)
            .await
            .map_err(source_err)?;
        let newest = commits
            .first()
            .filter(|_| commits.iter().any(|c| c.id == app.draft.commit));
        let Some(newest) = newest else {
            self.note(format!(
                "app {}: the saved draft does not descend from the recorded one; left as is",
                app.slug
            ));
            return Ok(());
        };
        let files = read_commit_files(state, app.repo_id, &newest.id).await?;
        let draft = pointer(newest, digest_of_files(&files));
        match state
            .apps
            .advance_draft(&app.id, &app.draft.commit, draft, None)
            .await
        {
            Ok(_) => {
                crate::apps::save::mark_draft_moved(state, &app.id).await;
                self.report.drafts_advanced.push(app.slug.clone());
            }
            Err(StoreError::Conflict(_)) => {
                self.note(format!("app {}: draft moved during reconcile", app.slug));
            }
            Err(err) => return Err(app_store_err(err)),
        }
        Ok(())
    }

    /// (c) What a deployer runs and the database does not know becomes releases, and its
    /// stamps become the floor of the app's revisions: a deployer never obeys a request
    /// below what it stamped.
    async fn adopt_observed(&mut self, target: Target) -> Result<(), ApiError> {
        let state = self.state;
        let Some((observed, received_at)) = state
            .apps
            .get_observed_report(target)
            .await
            .map_err(app_store_err)?
        else {
            return Ok(());
        };
        let mut by_app: BTreeMap<&str, Vec<&ObservedDeployment>> = BTreeMap::new();
        for d in &observed.deployments {
            by_app.entry(&d.app_id).or_default().push(d);
        }
        for (app_id, mut deployments) in by_app {
            deployments.sort_by_key(|d| (d.revision, d.release_number));
            match state.apps.get_app(app_id).await.map_err(app_store_err)? {
                Some(app) => {
                    self.adopt_deployments(target, &app, &deployments, received_at)
                        .await?;
                }
                None => self.note(format!(
                    "the {} deployer runs release {} of unknown app {app_id}",
                    target.as_str(),
                    deployments
                        .iter()
                        .map(|d| d.release_number.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                )),
            }
        }
        Ok(())
    }

    /// `deployments` are one app's, the last order the deployer obeyed at the end. Orders
    /// above the app's revision were given after the backup: on prod the last one says which
    /// release is live, on either target a stopped one says the app was paused.
    async fn adopt_deployments(
        &mut self,
        target: Target,
        app: &AppRecord,
        deployments: &[&ObservedDeployment],
        received_at: DateTime<Utc>,
    ) -> Result<(), ApiError> {
        let state = self.state;
        let Some(last) = deployments.last() else {
            return Ok(());
        };
        let floor = last.revision;
        let recorded = match target {
            Target::Dev => app.dev_revision,
            Target::Prod => app.prod_revision,
        };
        let mut last_is_known = false;
        for d in deployments {
            let known = state
                .apps
                .get_release(&app.id, d.release_number)
                .await
                .map_err(app_store_err)?;
            match known {
                Some(known) if known.release_id != d.release_id => {
                    last_is_known = false;
                    self.note(format!(
                        "app {}: release {} on {} has a different release ID than recorded; left alone",
                        app.slug,
                        d.release_number,
                        target.as_str()
                    ));
                }
                Some(_) => last_is_known = true,
                None => {
                    // Requested `stopped`; the last prod order is adopted below.
                    let record = self.rediscovered_release(target, app, d, floor, received_at);
                    last_is_known = state
                        .apps
                        .insert_rediscovered_release(record)
                        .await
                        .map_err(app_store_err)?;
                    if last_is_known {
                        self.report.releases_rediscovered.push(format!(
                            "{} release {} on {}",
                            app.slug,
                            d.release_number,
                            target.as_str()
                        ));
                        if target == Target::Dev {
                            self.note(format!(
                                "{} release {}: its review is stopped; deploy it again to review it",
                                app.slug, d.release_number
                            ));
                        }
                    }
                }
            }
        }
        if floor <= recorded {
            return Ok(());
        }
        let raise_to = match target {
            // The requests differ from what is stamped, so they need a revision of their own.
            Target::Dev => floor + 1,
            Target::Prod if last_is_known => {
                let host = state.app_settings.prod_host(&app.slug).unwrap_or_default();
                state
                    .apps
                    .adopt_prod_release(&app.id, last.release_number, floor, &host)
                    .await
                    .map_err(app_store_err)?;
                self.report.releases_rediscovered.push(format!(
                    "{} release {} live on prod",
                    app.slug, last.release_number
                ));
                floor
            }
            Target::Prod => floor + 1,
        };
        state
            .apps
            .raise_revision(&app.id, target, raise_to)
            .await
            .map_err(app_store_err)?;
        if app.state == AppState::Active && last.state == ObservedState::Stopped {
            state
                .apps
                .set_app_paused(
                    &app.id,
                    Some(PauseInfo {
                        reason: format!(
                            "{} was stopped at revision {floor} after the backup was taken; resume it if that pause is no longer wanted",
                            target.as_str()
                        ),
                        actor_upn: "reconcile".into(),
                    }),
                    Utc::now(),
                )
                .await
                .map_err(app_store_err)?;
            self.note(format!(
                "app {} is paused: the {} deployer reports release {} stopped at revision {floor}, newer than the backup",
                app.slug,
                target.as_str(),
                last.release_number
            ));
        } else if app.state == AppState::Paused && target == Target::Prod {
            // The stamp says serve; staying paused is a new order.
            state
                .apps
                .raise_revision(&app.id, target, floor + 1)
                .await
                .map_err(app_store_err)?;
        }
        Ok(())
    }

    fn rediscovered_release(
        &self,
        target: Target,
        app: &AppRecord,
        d: &ObservedDeployment,
        floor: u64,
        received_at: DateTime<Utc>,
    ) -> ReleaseRecord {
        let settings = &self.state.app_settings;
        let served_at = (d.state == ObservedState::Serving).then_some(received_at);
        let observed = |revision, host| TargetRecord {
            requested: RequestedState::Stopped,
            observed: d.state,
            revision,
            observed_revision: Some(d.revision),
            observed_at: Some(received_at),
            host,
            ..TargetRecord::none()
        };
        let (mut dev, mut prod) = (TargetRecord::none(), TargetRecord::none());
        match target {
            Target::Dev => {
                let host = settings.apps_dev_domain.as_deref().map(|domain| {
                    let nonce = random_lower_alnum(6);
                    review_host(&app.slug, d.release_number, &nonce, domain)
                });
                dev = observed(floor + 1, host);
            }
            Target::Prod => prod = observed(floor, settings.prod_host(&app.slug)),
        }
        let now = Utc::now();
        ReleaseRecord {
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
            dev_served_at: served_at.filter(|_| target == Target::Dev),
            prod_last_healthy_at: served_at.filter(|_| target == Target::Prod),
            prod_published_revision: None,
            owner_confirmed_by: None,
            owner_confirmed_by_upn: None,
            owner_confirmed_at: None,
            created_by: RECONCILE_ACTOR.into(),
            created_by_upn: "reconcile".into(),
            created_at: now,
            updated_at: now,
            rediscovered: true,
        }
    }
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
