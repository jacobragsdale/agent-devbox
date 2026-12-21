//! One conformance suite for the app records and the workspace disk rules, run against the
//! memory stores always and against PostgreSQL when `TEST_DATABASE_URL` is set.

use std::sync::Arc;

use agent_devbox_protocol::{
    compute_initial_lease, AccessScope, AppRole, AppState, BuildStatus, ConfirmationKind,
    ConfirmationState, DiskState, ObservedDeployment, ObservedReport, ObservedState, PrincipalKind,
    RequestedState, Target,
};
use agent_devbox_server::apps::release_store::{
    new_grant_id, review_host, BuildUpdate, ConfirmEffect, ConfirmationRecord, DecideOutcome,
    DecideRequest, GrantRecord, NewRelease, ObservedOutcome, ObservedUpdate, PauseInfo,
    ReleaseRecord, TargetRecord,
};
use agent_devbox_server::apps::store::RollbackPrompt;
use agent_devbox_server::apps::{
    AppRecord, AppStore, DraftPointer, EditorSessionRecord, MemoryAppStore, NewOperation,
    OperationState, PgAppStore,
};
use agent_devbox_server::store::{
    generate_workspace_id, MemoryStore, NewWorkspaceInput, PgStore, Store, StoreError,
};
use agent_devbox_source::BuildRunState;
use chrono::{DateTime, Duration, Utc};
use futures_util::future::join_all;
use serde_json::json;

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap()
}

fn op(actor: &str, request_id: &str, app_id: &str, unique_key: Option<String>) -> NewOperation {
    NewOperation {
        actor_id: actor.into(),
        kind: "app.create".into(),
        request_id: request_id.into(),
        app_id: Some(app_id.into()),
        unique_key,
        input: json!({ "request": request_id }),
    }
}

fn app(id: &str, slug: &str, owner: &str, commit: &str) -> AppRecord {
    let at = now();
    AppRecord {
        id: id.into(),
        slug: slug.into(),
        name: format!("Name of {slug}"),
        purpose: "Tracks 100% of the_milestones".into(),
        sbu: "fi".into(),
        env_id: "fi/python-data".into(),
        owner_id: owner.into(),
        owner_upn: "bob@contoso.com".into(),
        owner_name: "Bob Builder".into(),
        state: AppState::Active,
        pause_reason: None,
        paused_by_upn: None,
        paused_at: None,
        rollback_prompt: None,
        data_mode: "synthetic".into(),
        repo_id: rand_repo_id(),
        repo_full_name: format!("contoso-apps/app-{id}"),
        template: "mini".into(),
        template_version: "1.0.0".into(),
        frozen_paths: vec!["deps.lock".into()],
        initial_commit: commit.into(),
        draft: DraftPointer {
            commit: commit.into(),
            tree_digest: format!("sha256:{}", "1".repeat(64)),
            saved_at: at,
            message: Some("first".into()),
        },
        editor_session: None,
        access_revision: 0,
        dev_revision: 0,
        prod_revision: 0,
        created_at: at,
        updated_at: at,
    }
}

fn rand_repo_id() -> u64 {
    // Unique per run so a shared test database never collides.
    u64::from(uuid::Uuid::new_v4().as_fields().0) + 1_000_000
}

fn workspace(owner: &str, slug: &str, app_id: Option<&str>) -> NewWorkspaceInput {
    NewWorkspaceInput {
        id: generate_workspace_id(),
        slug: slug.into(),
        owner_id: owner.into(),
        owner_upn: "bob@contoso.com".into(),
        env_id: "fi/python-data".into(),
        namespace: "adb-sbu-fi".into(),
        pinned_digest: format!("contoso.azurecr.io/dev@sha256:{}", "a".repeat(64)),
        repo_provider_id: None,
        repo_url: None,
        lease: compute_initial_lease(now(), 10, 480),
        host_pubkey: "fixture-public-key".into(),
        secret_name: "test-host".into(),
        app_id: app_id.map(Into::into),
    }
}

async fn app_store_conformance(apps: Arc<dyn AppStore>) {
    let owner = uuid::Uuid::new_v4().to_string();
    let other = uuid::Uuid::new_v4().to_string();
    let tag = &owner[..8];
    let app_id = format!("a{tag}");
    let slug = format!("ops-{tag}");

    // begin_operation is insert-or-get, under concurrency too.
    let begins = (0..6).map(|_| {
        apps.begin_operation(op(
            &owner,
            "req-1",
            &app_id,
            Some(format!("app-slug:{slug}")),
        ))
    });
    let results: Vec<_> = join_all(begins).await;
    let created = results
        .iter()
        .filter(|r| matches!(r, Ok((_, true))))
        .count();
    assert_eq!(created, 1, "{results:?}");
    let first = results[0].as_ref().unwrap().0.clone();
    assert!(results.iter().all(|r| r.as_ref().unwrap().0.id == first.id));
    assert_eq!(first.state, OperationState::Pending);
    assert!(apps.slug_taken(&slug).await.unwrap());
    assert!(!apps.slug_taken(&format!("free-{tag}")).await.unwrap());
    // Another request cannot reserve a slug that is taken.
    assert!(matches!(
        apps.begin_operation(op(
            &owner,
            "req-2",
            "other",
            Some(format!("app-slug:{slug}"))
        ))
        .await,
        Err(StoreError::Conflict(_))
    ));
    // Same request ID, different actor: a different operation.
    let (theirs, made) = apps
        .begin_operation(op(&other, "req-1", "x", None))
        .await
        .unwrap();
    assert!(made);
    assert_ne!(theirs.id, first.id);

    let progressed = apps
        .record_operation_progress(&first.id, json!({ "repo_id": 7 }))
        .await
        .unwrap();
    let progressed = apps
        .record_operation_progress(&progressed.id, json!({ "commit": "c1" }))
        .await
        .unwrap();
    assert_eq!(progressed.progress, json!({ "repo_id": 7, "commit": "c1" }));
    assert_eq!(
        apps.get_operation(&owner, "app.create", "req-1")
            .await
            .unwrap()
            .unwrap()
            .progress,
        progressed.progress
    );
    assert_eq!(
        apps.list_pending_operations(&app_id).await.unwrap().len(),
        1
    );

    // insert_app stores the app and finishes its operation; a repeat returns the row.
    let record = app(&app_id, &slug, &owner, "c1");
    let stored = apps
        .insert_app(record.clone(), &first.id, json!({ "app_id": app_id }))
        .await
        .unwrap();
    assert_eq!(stored.id, record.id);
    assert_eq!(stored.draft, record.draft);
    assert_eq!(stored.frozen_paths, record.frozen_paths);
    let again = apps
        .insert_app(record.clone(), &first.id, json!({}))
        .await
        .unwrap();
    assert_eq!(again.id, stored.id);
    let done = apps
        .get_operation(&owner, "app.create", "req-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.state, OperationState::Done);
    assert_eq!(done.result, Some(json!({ "app_id": app_id })));
    assert!(apps
        .list_pending_operations(&app_id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(apps.get_app(&slug).await.unwrap().unwrap().id, app_id);
    assert_eq!(apps.get_app(&app_id).await.unwrap().unwrap().slug, slug);
    assert!(apps.get_app("missing-app").await.unwrap().is_none());

    // Search: case-insensitive over name, slug, purpose; LIKE wildcards are literal.
    for (q, hits) in [
        (Some("NAME OF"), 1),
        (Some(tag), 1),
        (Some("100%"), 1),
        (Some("the_mile"), 1),
        (Some("%"), 1),
        (Some("_x"), 0),
        (Some("nothing"), 0),
        (None, 1),
    ] {
        assert_eq!(
            apps.list_apps_for_owner(&owner, q).await.unwrap().len(),
            hits,
            "{q:?}"
        );
    }
    assert!(apps
        .list_apps_for_owner(&other, None)
        .await
        .unwrap()
        .is_empty());

    // advance_draft is a compare-and-set that also finishes the save's operation.
    let (save_op, _) = apps
        .begin_operation(NewOperation {
            kind: "app.save".into(),
            ..op(&owner, "save-1", &app_id, None)
        })
        .await
        .unwrap();
    let next = DraftPointer {
        commit: "c2".into(),
        tree_digest: format!("sha256:{}", "2".repeat(64)),
        saved_at: now(),
        message: Some("second".into()),
    };
    let advanced = apps
        .advance_draft(
            &app_id,
            "c1",
            next.clone(),
            Some((&save_op.id, json!({ "commit": "c2" }))),
        )
        .await
        .unwrap();
    assert_eq!(advanced.draft, next);
    // Already at the target: accepted.
    apps.advance_draft(&app_id, "c1", next.clone(), None)
        .await
        .unwrap();
    // From anywhere else: conflict, pointer unchanged.
    let stray = DraftPointer {
        commit: "c9".into(),
        ..next.clone()
    };
    assert!(matches!(
        apps.advance_draft(&app_id, "c1", stray, None).await,
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        apps.get_app(&app_id).await.unwrap().unwrap().draft.commit,
        "c2"
    );
    assert_eq!(
        apps.get_operation(&owner, "app.save", "save-1")
            .await
            .unwrap()
            .unwrap()
            .state,
        OperationState::Done
    );
    let (failed, _) = apps
        .begin_operation(NewOperation {
            kind: "app.save".into(),
            ..op(&owner, "save-2", &app_id, None)
        })
        .await
        .unwrap();
    let failed = apps
        .finish_operation(
            &failed.id,
            OperationState::Failed,
            json!({ "code": "conflict" }),
        )
        .await
        .unwrap();
    assert_eq!(failed.state, OperationState::Failed);

    // Writer session: compare-and-set on the stored session ID; extension only when live.
    let t = now();
    let s1 = EditorSessionRecord {
        id: "es-1".into(),
        holder_id: owner.clone(),
        holder_upn: "bob@contoso.com".into(),
        expires_at: t + Duration::minutes(30),
    };
    apps.set_editor_session(&app_id, None, Some(s1.clone()))
        .await
        .unwrap();
    assert!(matches!(
        apps.set_editor_session(&app_id, None, Some(s1.clone()))
            .await,
        Err(StoreError::Conflict(_))
    ));
    let s2 = EditorSessionRecord {
        id: "es-2".into(),
        ..s1.clone()
    };
    let racers = (0..4).map(|_| apps.set_editor_session(&app_id, Some("es-1"), Some(s2.clone())));
    let won = join_all(racers)
        .await
        .into_iter()
        .filter(|r| r.is_ok())
        .count();
    assert_eq!(won, 1, "exactly one take-over wins");
    let extended = apps
        .extend_editor_session(&app_id, t, t + Duration::minutes(45))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(extended.id, "es-2");
    assert_eq!(extended.expires_at, t + Duration::minutes(45));
    // Never shortened.
    let kept = apps
        .extend_editor_session(&app_id, t, t + Duration::minutes(5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.expires_at, t + Duration::minutes(45));
    // Not revived once expired.
    assert!(apps
        .extend_editor_session(&app_id, t + Duration::hours(2), t + Duration::hours(3))
        .await
        .unwrap()
        .is_none());
    let cleared = apps
        .set_editor_session(&app_id, Some("es-2"), None)
        .await
        .unwrap();
    assert!(cleared.editor_session.is_none());
    assert!(apps
        .list_apps()
        .await
        .unwrap()
        .iter()
        .any(|a| a.id == app_id));
}

async fn disk_conformance(store: Arc<dyn Store>, apps: Arc<dyn AppStore>) {
    let owner = uuid::Uuid::new_v4().to_string();
    let tag = &owner[..8];
    let app_id = format!("d{tag}");
    let (create, _) = apps
        .begin_operation(op(&owner, "c", &app_id, None))
        .await
        .unwrap();
    apps.insert_app(
        app(&app_id, &format!("disk-{tag}"), &owner, "c1"),
        &create.id,
        json!({}),
    )
    .await
    .unwrap();

    let ws = store
        .create_workspace_with_quota(workspace(&owner, "keeper", Some(&app_id)), 2, 5)
        .await
        .unwrap();
    assert_eq!(ws.app_id.as_deref(), Some(app_id.as_str()));
    assert_eq!(ws.disk_state, Some(DiskState::Clean));
    assert_eq!(
        store.get_app_workspace(&app_id).await.unwrap().unwrap().id,
        ws.id
    );

    // A save's report, then an unreported stop of a running workspace: dirty stays dirty.
    store
        .set_disk_state(&ws.id, DiskState::Dirty)
        .await
        .unwrap();
    let stopped = store.set_workspace_stopped(&ws.id).await.unwrap();
    assert_eq!(stopped.disk_state, Some(DiskState::Dirty));
    // A helper report wins.
    let reported = store
        .set_workspace_stopped_reported(&ws.id, DiskState::Clean)
        .await
        .unwrap();
    assert_eq!(reported.disk_state, Some(DiskState::Clean));
    // An unreported stop of a running clean workspace: unknown.
    store
        .set_workspace_running(&ws.id, &owner, compute_initial_lease(now(), 10, 480), 2)
        .await
        .unwrap();
    assert_eq!(
        store
            .set_workspace_stopped(&ws.id)
            .await
            .unwrap()
            .disk_state,
        Some(DiskState::Unknown)
    );
    // Standalone workspaces carry no disk state.
    let plain = store
        .create_workspace_with_quota(workspace(&owner, "plain", None), 2, 5)
        .await
        .unwrap();
    assert_eq!(
        store
            .set_workspace_stopped(&plain.id)
            .await
            .unwrap()
            .disk_state,
        None
    );

    // Hold: out of the quota, frees the name, cannot start, listed until released.
    let t = now();
    let held = store
        .hold_workspace(&ws.id, t + Duration::days(14), "workspace deleted", t)
        .await
        .unwrap();
    assert!(held.is_held());
    assert_eq!(held.held_until, Some(t + Duration::days(14)));
    assert_eq!(held.held_at, Some(t));
    let quota = store.quota_for_owner(&owner, 2, 5).await.unwrap();
    assert_eq!(quota.total_workspaces, 1);
    assert_eq!(quota.running_workspaces, 0);
    assert!(store.get_app_workspace(&app_id).await.unwrap().is_none());
    assert!(matches!(
        store
            .set_workspace_running(&ws.id, &owner, compute_initial_lease(now(), 10, 480), 2)
            .await,
        Err(StoreError::Conflict(_))
    ));
    let listed = store.list_held_workspaces(Some(&app_id)).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(store
        .list_held_workspaces(None)
        .await
        .unwrap()
        .iter()
        .any(|w| w.id == ws.id));
    assert!(store
        .list_held_workspaces(Some("no-such-app"))
        .await
        .unwrap()
        .is_empty());

    // A fresh workspace takes the name while the old disk is held.
    let fresh = store
        .create_workspace_with_quota(workspace(&owner, "keeper", Some(&app_id)), 2, 5)
        .await
        .unwrap();
    assert_eq!(
        store.get_app_workspace(&app_id).await.unwrap().unwrap().id,
        fresh.id
    );
    assert_eq!(
        store
            .get_workspace_for_owner(&owner, "keeper")
            .await
            .unwrap()
            .unwrap()
            .id,
        fresh.id,
        "the live workspace wins the name"
    );
    assert_eq!(
        store
            .get_workspace_for_owner(&owner, &ws.id)
            .await
            .unwrap()
            .unwrap()
            .id,
        ws.id
    );

    let later = t + Duration::days(30);
    assert_eq!(
        store.extend_hold(&ws.id, later).await.unwrap().held_until,
        Some(later)
    );
    // Returned beside a live workspace of the same name: renamed.
    let returned = store.return_held(&ws.id).await.unwrap();
    assert!(!returned.is_held());
    assert_ne!(returned.slug, "keeper");
    assert!(returned.slug.starts_with("keeper-"));
    assert!(returned.slug.len() <= 32);
    assert!(store
        .list_held_workspaces(Some(&app_id))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .quota_for_owner(&owner, 2, 5)
            .await
            .unwrap()
            .total_workspaces,
        3
    );
    assert!(matches!(
        store.extend_hold(&returned.id, later).await,
        Err(StoreError::NotFound)
    ));
    store.set_workspace_deleted(&returned.id).await.unwrap();
}

const DEV_DOMAIN: &str = "review.example.org";

fn release_op(owner: &str, request_id: &str, app_id: &str) -> NewOperation {
    NewOperation {
        actor_id: owner.into(),
        kind: "release.create".into(),
        request_id: request_id.into(),
        app_id: Some(app_id.into()),
        unique_key: None,
        input: json!({}),
    }
}

fn new_release(app_id: &str, release_id: &str, commit: &str, owner: &str) -> NewRelease {
    let at = now();
    NewRelease {
        app_id: app_id.into(),
        release_id: release_id.into(),
        source_commit: commit.into(),
        template_version: "1.0.0".into(),
        host_nonce: "abc123".into(),
        dev_domain: DEV_DOMAIN.into(),
        expires_at: at + Duration::hours(72),
        created_by: owner.into(),
        created_by_upn: "bob@contoso.com".into(),
        now: at,
    }
}

#[allow(clippy::too_many_arguments)]
fn confirmation(
    id: &str,
    app: &AppRecord,
    kind: ConfirmationKind,
    role: AppRole,
    release: Option<(u32, &str)>,
    parent: Option<&str>,
    minutes: i64,
) -> ConfirmationRecord {
    let at = now();
    ConfirmationRecord {
        id: id.into(),
        app_id: app.id.clone(),
        kind,
        state: ConfirmationState::Pending,
        required_role: role,
        requested_by: app.owner_id.clone(),
        requested_by_upn: app.owner_upn.clone(),
        summary: format!("{kind:?} for {}", app.slug),
        payload: json!({ "target": "prod" }),
        access_revision: app.access_revision,
        prod_revision: release.map(|_| app.prod_revision),
        image_digest: release.map(|(_, d)| d.to_string()),
        release_number: release.map(|(n, _)| n),
        operation_id: None,
        parent_id: parent.map(Into::into),
        expires_at: at + Duration::minutes(minutes),
        decided_by: None,
        decided_by_upn: None,
        decided_at: None,
        created_at: at,
    }
}

fn grant(app_id: &str, scope: AccessScope, principal: &str, conf: &str) -> GrantRecord {
    GrantRecord {
        id: new_grant_id(),
        app_id: app_id.into(),
        scope,
        principal_kind: PrincipalKind::User,
        principal_id: principal.into(),
        display_name: format!("User {principal}"),
        expires_at: match scope {
            AccessScope::Prod => None,
            AccessScope::Review { .. } => Some(now() + Duration::hours(72)),
        },
        granted_by: "owner".into(),
        granted_by_upn: "bob@contoso.com".into(),
        granted_at: now(),
        confirmation_id: Some(conf.into()),
        suspended_at: None,
        suspended_reason: None,
    }
}

fn decide(
    id: &str,
    actor: &str,
    confirm: bool,
    group: &[&str],
    effect: ConfirmEffect,
) -> DecideRequest {
    DecideRequest {
        confirmation_id: id.into(),
        confirm,
        actor_id: actor.into(),
        actor_upn: format!("{actor}@contoso.com"),
        now: now(),
        group: group.iter().map(|g| g.to_string()).collect(),
        effect,
    }
}

fn digest(n: u8) -> String {
    format!("sha256:{}", format!("{n:02x}").repeat(32))
}

async fn get_app(apps: &Arc<dyn AppStore>, id: &str) -> AppRecord {
    apps.get_app(id).await.unwrap().unwrap()
}

async fn release(apps: &Arc<dyn AppStore>, app_id: &str, n: u32) -> ReleaseRecord {
    apps.get_release(app_id, n).await.unwrap().unwrap()
}

/// Releases, observed state, confirmations, grants, pause and recovery records.
async fn release_store_conformance(apps: Arc<dyn AppStore>) {
    let owner = uuid::Uuid::new_v4().to_string();
    let tag = &owner[..8];
    let app_id = format!("r{tag}");
    let slug = format!("rel-{tag}");
    let (create, _) = apps
        .begin_operation(op(
            &owner,
            &format!("c-{tag}"),
            &app_id,
            Some(format!("app-slug:{slug}")),
        ))
        .await
        .unwrap();
    let record = app(&app_id, &slug, &owner, "c1");
    apps.insert_app(record, &create.id, json!({}))
        .await
        .unwrap();

    // --- create_release ---------------------------------------------------------------
    let rid1 = format!("rel1{tag}");
    let (op1, _) = apps
        .begin_operation(release_op(&owner, "d1", &app_id))
        .await
        .unwrap();
    let (r1, created) = apps
        .create_release(new_release(&app_id, &rid1, "c1", &owner), &op1.id)
        .await
        .unwrap();
    assert!(created);
    assert_eq!(r1.number, 1);
    assert_eq!(r1.build, BuildStatus::Pending);
    assert_eq!(r1.dev.requested, RequestedState::Serve);
    assert_eq!(r1.dev.revision, 1);
    assert_eq!(r1.prod.requested, RequestedState::None);
    assert_eq!(
        r1.dev.host.as_deref(),
        Some(review_host(&slug, 1, "abc123", DEV_DOMAIN).as_str())
    );
    assert_eq!(get_app(&apps, &app_id).await.dev_revision, 1);
    let op = apps
        .get_operation(&owner, "release.create", "d1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.progress["number"], 1);
    // The same release ID again is the same release.
    let (again, created) = apps
        .create_release(new_release(&app_id, &rid1, "c1", &owner), &op1.id)
        .await
        .unwrap();
    assert!(!created);
    assert_eq!(again.number, 1);
    assert!(apps
        .create_release(new_release(&app_id, "x-no-op", "c1", &owner), "missing-op")
        .await
        .is_err());

    // Concurrent creates get distinct numbers.
    let mut ops = Vec::new();
    for i in 0..4 {
        let (o, _) = apps
            .begin_operation(release_op(&owner, &format!("dc{i}"), &app_id))
            .await
            .unwrap();
        ops.push(o.id);
    }
    let creates = ops.iter().enumerate().map(|(i, op_id)| {
        let apps = apps.clone();
        let new = new_release(&app_id, &format!("relc{i}{tag}"), &format!("cc{i}"), &owner);
        let op_id = op_id.clone();
        async move { apps.create_release(new, &op_id).await }
    });
    let mut numbers: Vec<u32> = join_all(creates)
        .await
        .into_iter()
        .map(|r| r.unwrap().0.number)
        .collect();
    numbers.sort_unstable();
    assert_eq!(numbers, vec![2, 3, 4, 5]);

    // --- lookups ----------------------------------------------------------------------
    assert_eq!(
        apps.get_release_by_id(&rid1).await.unwrap().unwrap().number,
        1
    );
    assert!(apps
        .get_release_by_id("nothing-here")
        .await
        .unwrap()
        .is_none());
    let host = r1.dev.host.clone().unwrap();
    assert_eq!(
        apps.find_release_by_dev_host(&host)
            .await
            .unwrap()
            .unwrap()
            .release_id,
        rid1
    );
    assert!(apps
        .find_release_by_dev_host("x.example.org")
        .await
        .unwrap()
        .is_none());
    let listed = apps.list_releases(&app_id).await.unwrap();
    assert_eq!(
        listed.iter().map(|r| r.number).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    let all = apps.list_all_releases().await.unwrap();
    assert_eq!(all.iter().filter(|r| r.app_id == app_id).count(), 5);

    // --- builds -----------------------------------------------------------------------
    let updated = apps
        .update_build(
            &rid1,
            BuildUpdate {
                status: Some(BuildStatus::Running),
                run_id: Some(9001),
                run_attempt: Some(1),
                artifact_name: Some("image-x".into()),
                url: Some("https://source.example.com/run/9001".into()),
                run_state: Some(BuildRunState::Succeeded),
                pipeline_commit: Some("e".repeat(40)),
                message: Some(Some("running".into())),
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.build_pipeline_commit, Some("e".repeat(40)));
    assert_eq!(updated.build, BuildStatus::Running);
    assert_eq!(updated.build_run_id, Some(9001));
    assert_eq!(updated.build_run_attempt, Some(1));
    assert_eq!(updated.build_artifact_name.as_deref(), Some("image-x"));
    assert_eq!(updated.build_run_state, Some(BuildRunState::Succeeded));
    assert_eq!(updated.build_message.as_deref(), Some("running"));
    let cleared = apps
        .update_build(
            &rid1,
            BuildUpdate {
                message: Some(None),
                ..BuildUpdate::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cleared.build_message, None);
    assert_eq!(cleared.build_run_id, Some(9001));
    let r5 = release(&apps, &app_id, 5).await;
    assert!(release(&apps, &app_id, 1).await.dev.revision < r5.dev.revision);
    let built = apps
        .record_built(&rid1, &digest(1), json!({ "run_id": 9001 }))
        .await
        .unwrap();
    assert_eq!(built.build, BuildStatus::Built);
    assert_eq!(built.image_digest.as_deref(), Some(digest(1).as_str()));
    // A review whose build lands after later reviews were requested gets a revision above
    // theirs: the deployer refuses a first stamp below the app's highest.
    assert!(built.dev.revision > r5.dev.revision, "{built:?}");
    assert_eq!(
        get_app(&apps, &app_id).await.dev_revision,
        built.dev.revision
    );
    let r1_rev = built.dev.revision;
    assert_eq!(
        apps.record_built(&rid1, &digest(1), json!({}))
            .await
            .unwrap()
            .dev
            .revision,
        r1_rev,
        "recording the same build again takes no new revision"
    );
    assert!(matches!(
        apps.record_built(&rid1, &digest(2), json!({})).await,
        Err(StoreError::Conflict(_))
    ));
    // A built release never goes back to running.
    let still = apps
        .update_build(
            &rid1,
            BuildUpdate {
                status: Some(BuildStatus::Running),
                ..BuildUpdate::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(still.build, BuildStatus::Built);
    // The same commit and template version reuse the image.
    let (op6, _) = apps
        .begin_operation(release_op(&owner, "d6", &app_id))
        .await
        .unwrap();
    let (r6, _) = apps
        .create_release(
            new_release(&app_id, &format!("rel6{tag}"), "c1", &owner),
            &op6.id,
        )
        .await
        .unwrap();
    assert_eq!(r6.number, 6);
    assert_eq!(r6.build, BuildStatus::Built);
    assert_eq!(r6.image_digest.as_deref(), Some(digest(1).as_str()));

    // --- observed ---------------------------------------------------------------------
    let at = now();
    // Only the requested revision counts, and prod serving only once requested.
    for (target, revision, state, want) in [
        (
            Target::Dev,
            r1_rev + 1,
            ObservedState::Serving,
            ObservedOutcome::Refused("revision_ahead"),
        ),
        (
            Target::Prod,
            0,
            ObservedState::Serving,
            ObservedOutcome::Refused("not_requested"),
        ),
    ] {
        let outcome = apps
            .record_observed(
                &app_id,
                1,
                target,
                ObservedUpdate {
                    revision,
                    state,
                    message: None,
                    now: at,
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome, want);
    }
    let untouched = release(&apps, &app_id, 1).await;
    assert_eq!(untouched.dev.observed_revision, None);
    assert_eq!(untouched.prod_last_healthy_at, None);
    let seen = apps
        .record_observed(
            &app_id,
            1,
            Target::Dev,
            ObservedUpdate {
                revision: r1_rev,
                state: ObservedState::Serving,
                message: None,
                now: at,
            },
        )
        .await
        .unwrap();
    let seen = recorded(seen);
    assert_eq!(seen.dev.observed, ObservedState::Serving);
    assert_eq!(seen.dev.observed_revision, Some(r1_rev));
    assert_eq!(seen.dev_served_at, Some(at));
    assert!(
        apps.record_observed(
            &app_id,
            1,
            Target::Dev,
            ObservedUpdate {
                revision: r1_rev - 1,
                state: ObservedState::Failed,
                message: None,
                now: at
            }
        )
        .await
        .unwrap()
            == ObservedOutcome::Stale
    );
    let later = at + Duration::seconds(5);
    let stopped = apps
        .record_observed(
            &app_id,
            1,
            Target::Dev,
            ObservedUpdate {
                revision: r1_rev,
                state: ObservedState::Stopped,
                message: Some("gone".into()),
                now: later,
            },
        )
        .await
        .unwrap();
    let stopped = recorded(stopped);
    assert_eq!(stopped.dev_served_at, Some(at), "first serve is kept");
    assert_eq!(stopped.dev.message.as_deref(), Some("gone"));

    // --- release confirmation and the prod switch --------------------------------------
    let app_now = get_app(&apps, &app_id).await;
    let conf_id = format!("cf-rel-{tag}");
    let d1 = digest(1);
    apps.insert_confirmations(vec![confirmation(
        &conf_id,
        &app_now,
        ConfirmationKind::Release,
        AppRole::Owner,
        Some((1, &d1)),
        None,
        15,
    )])
    .await
    .unwrap();
    assert_eq!(
        apps.get_confirmation(&conf_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ConfirmationState::Pending
    );
    assert_eq!(
        apps.list_confirmations(&app_id, true).await.unwrap().len(),
        1
    );
    let switch = ConfirmEffect::ProdSwitch {
        release: 1,
        prod_host: format!("{slug}.apps.example.net"),
        rollback: false,
        rollback_prompt: None,
    };
    let decisions = (0..3)
        .map(|_| apps.decide_confirmation(decide(&conf_id, &owner, true, &[], switch.clone())));
    let outcomes = join_all(decisions).await;
    let applied = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(DecideOutcome::Decided { applied: true, .. })))
        .count();
    assert_eq!(applied, 1, "{outcomes:?}");
    assert!(outcomes.iter().all(|o| matches!(
        o,
        Ok(DecideOutcome::Decided { .. }) | Ok(DecideOutcome::NotPending(_))
    )));
    let r1 = release(&apps, &app_id, 1).await;
    assert_eq!(r1.prod.requested, RequestedState::Serve);
    assert_eq!(r1.prod.revision, 1);
    assert_eq!(
        r1.prod.host.as_deref(),
        Some(format!("{slug}.apps.example.net").as_str())
    );
    assert!(r1.owner_confirmed_at.is_some());
    assert!(!r1.prod_rollback);
    assert_eq!(get_app(&apps, &app_id).await.prod_revision, 1);
    assert_eq!(
        apps.list_confirmations(&app_id, true).await.unwrap().len(),
        0
    );
    assert_eq!(
        apps.list_confirmations(&app_id, false).await.unwrap().len(),
        1
    );
    // A decision whose effect fails changes nothing, in either store.
    let app_live = get_app(&apps, &app_id).await;
    let broken_id = format!("cf-broken-{tag}");
    apps.insert_confirmations(vec![confirmation(
        &broken_id,
        &app_live,
        ConfirmationKind::Release,
        AppRole::Owner,
        Some((1, &d1)),
        None,
        15,
    )])
    .await
    .unwrap();
    let broken = ConfirmEffect::ProdSwitch {
        release: 999,
        prod_host: format!("{slug}.apps.example.net"),
        rollback: true,
        rollback_prompt: None,
    };
    assert!(apps
        .decide_confirmation(decide(&broken_id, &owner, true, &[], broken))
        .await
        .is_err());
    assert_eq!(
        apps.get_confirmation(&broken_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ConfirmationState::Pending
    );
    assert_eq!(get_app(&apps, &app_id).await.prod_revision, 1);
    let still = release(&apps, &app_id, 1).await;
    assert_eq!(still.prod.requested, RequestedState::Serve);
    assert!(!still.prod_rollback);
    apps.decide_confirmation(decide(&broken_id, &owner, false, &[], ConfirmEffect::None))
        .await
        .unwrap();
    // Prod serving records health; publishing records the revision.
    let healthy = apps
        .record_observed(
            &app_id,
            1,
            Target::Prod,
            ObservedUpdate {
                revision: 1,
                state: ObservedState::Serving,
                message: None,
                now: at,
            },
        )
        .await
        .unwrap();
    let healthy = recorded(healthy);
    assert_eq!(healthy.prod_last_healthy_at, Some(at));
    assert_eq!(healthy.prod.observed_revision, Some(1));
    apps.mark_published(&app_id, 1, 1).await.unwrap();
    assert_eq!(
        release(&apps, &app_id, 1).await.prod_published_revision,
        Some(1)
    );
    // A confirmation bound to the old prod revision is superseded.
    let stale_id = format!("cf-stale-{tag}");
    apps.insert_confirmations(vec![confirmation(
        &stale_id,
        &app_now,
        ConfirmationKind::Release,
        AppRole::Owner,
        Some((1, &d1)),
        None,
        15,
    )])
    .await
    .unwrap();
    assert!(matches!(
        apps.decide_confirmation(decide(&stale_id, &owner, true, &[], switch.clone()))
            .await
            .unwrap(),
        DecideOutcome::Superseded(_)
    ));
    // An expired one is expired, even for a rejection.
    let app_now = get_app(&apps, &app_id).await;
    let old_id = format!("cf-old-{tag}");
    apps.insert_confirmations(vec![confirmation(
        &old_id,
        &app_now,
        ConfirmationKind::Release,
        AppRole::Owner,
        Some((1, &d1)),
        None,
        -1,
    )])
    .await
    .unwrap();
    assert!(matches!(
        apps.decide_confirmation(decide(&old_id, &owner, false, &[], ConfirmEffect::None))
            .await
            .unwrap(),
        DecideOutcome::Expired(_)
    ));

    // --- grants: both confirmations, then the effect ------------------------------------
    let viewer = format!("viewer-{tag}");
    let owner_conf = format!("cf-g-{tag}");
    let approver_conf = format!("cf-a-{tag}");
    apps.insert_confirmations(vec![
        confirmation(
            &owner_conf,
            &app_now,
            ConfirmationKind::Grant,
            AppRole::Owner,
            None,
            None,
            15,
        ),
        confirmation(
            &approver_conf,
            &app_now,
            ConfirmationKind::AudienceApproval,
            AppRole::Approver,
            None,
            Some(&owner_conf),
            15,
        ),
    ])
    .await
    .unwrap();
    // All or nothing: a duplicate ID refuses the whole batch.
    assert!(apps
        .insert_confirmations(vec![
            confirmation(
                &format!("cf-new-{tag}"),
                &app_now,
                ConfirmationKind::Grant,
                AppRole::Owner,
                None,
                None,
                15
            ),
            confirmation(
                &owner_conf,
                &app_now,
                ConfirmationKind::Grant,
                AppRole::Owner,
                None,
                None,
                15
            ),
        ])
        .await
        .is_err());
    assert!(apps
        .get_confirmation(&format!("cf-new-{tag}"))
        .await
        .unwrap()
        .is_none());
    let grants = ConfirmEffect::Grants(vec![grant(
        &app_id,
        AccessScope::Prod,
        &viewer,
        &owner_conf,
    )]);
    let first = apps
        .decide_confirmation(decide(
            &owner_conf,
            &owner,
            true,
            &[&approver_conf],
            grants.clone(),
        ))
        .await
        .unwrap();
    assert!(
        matches!(first, DecideOutcome::Decided { applied: false, .. }),
        "{first:?}"
    );
    assert!(apps.list_grants(&app_id).await.unwrap().is_empty());
    let second = apps
        .decide_confirmation(decide(
            &approver_conf,
            "approver",
            true,
            &[&owner_conf],
            grants,
        ))
        .await
        .unwrap();
    assert!(
        matches!(second, DecideOutcome::Decided { applied: true, .. }),
        "{second:?}"
    );
    let listed = apps.list_grants(&app_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].is_active(now()));
    let revision = get_app(&apps, &app_id).await.access_revision;
    assert_eq!(revision, app_now.access_revision + 1);
    // A rejection supersedes the rest of its group.
    let app_now = get_app(&apps, &app_id).await;
    let (g2, a2) = (format!("cf-g2-{tag}"), format!("cf-a2-{tag}"));
    apps.insert_confirmations(vec![
        confirmation(
            &g2,
            &app_now,
            ConfirmationKind::Grant,
            AppRole::Owner,
            None,
            None,
            15,
        ),
        confirmation(
            &a2,
            &app_now,
            ConfirmationKind::AudienceApproval,
            AppRole::Approver,
            None,
            Some(&g2),
            15,
        ),
    ])
    .await
    .unwrap();
    let rejected = apps
        .decide_confirmation(decide(&g2, &owner, false, &[&a2], ConfirmEffect::None))
        .await
        .unwrap();
    assert!(
        matches!(rejected, DecideOutcome::Decided { applied: false, ref record } if record.state == ConfirmationState::Rejected)
    );
    assert_eq!(
        apps.get_confirmation(&a2).await.unwrap().unwrap().state,
        ConfirmationState::Superseded
    );
    // Removal bumps the revision.
    let ids: Vec<String> = listed.iter().map(|g| g.id.clone()).collect();
    let bumped = apps.remove_grants(&app_id, &ids).await.unwrap();
    assert_eq!(bumped, revision + 1);
    assert!(apps.list_grants(&app_id).await.unwrap().is_empty());

    // A review grant goes with its review.
    let app_now = get_app(&apps, &app_id).await;
    let rg = format!("cf-rg-{tag}");
    apps.insert_confirmations(vec![confirmation(
        &rg,
        &app_now,
        ConfirmationKind::Grant,
        AppRole::Owner,
        None,
        None,
        15,
    )])
    .await
    .unwrap();
    apps.decide_confirmation(decide(
        &rg,
        &owner,
        true,
        &[],
        ConfirmEffect::Grants(vec![grant(
            &app_id,
            AccessScope::Review { release: 2 },
            &viewer,
            &rg,
        )]),
    ))
    .await
    .unwrap();
    assert_eq!(apps.list_grants(&app_id).await.unwrap().len(), 1);
    let dev_before = get_app(&apps, &app_id).await.dev_revision;
    let expired = apps
        .stop_expired_reviews(now() + Duration::hours(100))
        .await
        .unwrap();
    let mine: Vec<&ReleaseRecord> = expired.iter().filter(|r| r.app_id == app_id).collect();
    assert!(mine.len() >= 5);
    // Expiry is a change of request, so it takes one new revision for the app.
    let dev_after = get_app(&apps, &app_id).await.dev_revision;
    assert_eq!(dev_after, dev_before + 1);
    assert!(mine.iter().all(|r| r.dev.revision == dev_after), "{mine:?}");
    assert!(apps.list_grants(&app_id).await.unwrap().is_empty());
    assert_eq!(
        release(&apps, &app_id, 2).await.dev.requested,
        RequestedState::Stopped
    );

    // --- expiry and supersession of pending confirmations -------------------------------
    let app_now = get_app(&apps, &app_id).await;
    for i in 0..2 {
        apps.insert_confirmations(vec![confirmation(
            &format!("cf-p{i}-{tag}"),
            &app_now,
            ConfirmationKind::Grant,
            AppRole::Owner,
            None,
            None,
            15,
        )])
        .await
        .unwrap();
    }
    assert!(
        apps.expire_confirmations(now() + Duration::hours(1))
            .await
            .unwrap()
            >= 2
    );
    assert_eq!(
        apps.get_confirmation(&format!("cf-p0-{tag}"))
            .await
            .unwrap()
            .unwrap()
            .state,
        ConfirmationState::Expired
    );
    apps.insert_confirmations(vec![confirmation(
        &format!("cf-p2-{tag}"),
        &app_now,
        ConfirmationKind::Grant,
        AppRole::Owner,
        None,
        None,
        15,
    )])
    .await
    .unwrap();
    assert_eq!(
        apps.supersede_pending_confirmations(Some(&app_id), now())
            .await
            .unwrap(),
        1
    );

    // --- pause ---------------------------------------------------------------------------
    let before = get_app(&apps, &app_id).await;
    let pending = format!("cf-pp-{tag}");
    apps.insert_confirmations(vec![confirmation(
        &pending,
        &before,
        ConfirmationKind::Grant,
        AppRole::Owner,
        None,
        None,
        15,
    )])
    .await
    .unwrap();
    let (paused, changed, superseded) = apps
        .set_app_paused(
            &app_id,
            Some(PauseInfo {
                reason: "audit".into(),
                actor_upn: "dana@contoso.com".into(),
            }),
            now(),
        )
        .await
        .unwrap();
    assert!(changed);
    assert_eq!(superseded, 1);
    assert_eq!(paused.state, AppState::Paused);
    assert_eq!(paused.pause_reason.as_deref(), Some("audit"));
    assert_eq!(paused.paused_by_upn.as_deref(), Some("dana@contoso.com"));
    assert_eq!(paused.dev_revision, before.dev_revision + 1);
    assert_eq!(paused.prod_revision, before.prod_revision + 1);
    assert_eq!(
        release(&apps, &app_id, 1).await.prod.revision,
        paused.prod_revision
    );
    let (_, changed, _) = apps
        .set_app_paused(
            &app_id,
            Some(PauseInfo {
                reason: "again".into(),
                actor_upn: "dana@contoso.com".into(),
            }),
            now(),
        )
        .await
        .unwrap();
    assert!(!changed);
    let (op7, _) = apps
        .begin_operation(release_op(&owner, "d7", &app_id))
        .await
        .unwrap();
    assert!(matches!(
        apps.create_release(
            new_release(&app_id, &format!("rel7{tag}"), "c1", &owner),
            &op7.id
        )
        .await,
        Err(StoreError::Conflict(_))
    ));
    let (resumed, changed, _) = apps.set_app_paused(&app_id, None, now()).await.unwrap();
    assert!(changed);
    assert_eq!(resumed.state, AppState::Active);
    assert_eq!(resumed.pause_reason, None);
    assert_eq!(resumed.prod_revision, paused.prod_revision + 1);

    // --- rollback prompt -----------------------------------------------------------------
    apps.set_rollback_prompt(
        &app_id,
        Some(RollbackPrompt {
            release: 1,
            draft_commit: "c9".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        get_app(&apps, &app_id).await.rollback_prompt,
        Some(RollbackPrompt {
            release: 1,
            draft_commit: "c9".into()
        })
    );
    apps.set_rollback_prompt(&app_id, None).await.unwrap();
    assert_eq!(get_app(&apps, &app_id).await.rollback_prompt, None);

    // --- observed reports, rediscovery, adoption ------------------------------------------
    let report = ObservedReport {
        deployments: vec![ObservedDeployment {
            app_id: app_id.clone(),
            release_number: 9,
            release_id: format!("rel9{tag}"),
            source_commit: "c9".into(),
            revision: 40,
            state: ObservedState::Serving,
            image_digest: Some(digest(9)),
            message: None,
        }],
    };
    apps.save_observed_report(Target::Prod, &report, at)
        .await
        .unwrap();
    let (stored, received) = apps
        .get_observed_report(Target::Prod)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored, report);
    assert_eq!(received, at);
    let mut found = release(&apps, &app_id, 1).await;
    found.number = 9;
    found.release_id = format!("rel9{tag}");
    found.source_commit = "c9".into();
    found.image_digest = Some(digest(9));
    found.dev = TargetRecord::none();
    found.prod = TargetRecord {
        requested: RequestedState::Serve,
        observed: ObservedState::Serving,
        revision: 40,
        host: Some(format!("{slug}.apps.example.net")),
        ..TargetRecord::none()
    };
    found.rediscovered = true;
    assert!(apps
        .insert_rediscovered_release(found.clone())
        .await
        .unwrap());
    assert!(!apps.insert_rediscovered_release(found).await.unwrap());
    assert!(release(&apps, &app_id, 9).await.rediscovered);
    // Stopping release 1 is a change of request: it carries the new revision.
    let stopped1 = release(&apps, &app_id, 1).await;
    assert_eq!(
        (stopped1.prod.requested, stopped1.prod.revision),
        (RequestedState::Stopped, 40)
    );
    assert!(get_app(&apps, &app_id).await.prod_revision >= 40);
    apps.adopt_prod_release(&app_id, 1, 41, &format!("{slug}.apps.example.net"))
        .await
        .unwrap();
    let adopted = release(&apps, &app_id, 1).await;
    assert_eq!(
        (adopted.prod.requested, adopted.prod.revision),
        (RequestedState::Serve, 41)
    );
    let stopped9 = release(&apps, &app_id, 9).await;
    assert_eq!(
        (stopped9.prod.requested, stopped9.prod.revision),
        (RequestedState::Stopped, 41)
    );
    assert!(get_app(&apps, &app_id).await.prod_revision >= 41);
    assert!(!adopted.prod_rollback);
    // Recovery raises the prod revision, never lowers it, and re-requests what serves.
    let raised = apps.raise_prod_revision(&app_id, 60).await.unwrap();
    assert_eq!(raised, 60);
    assert_eq!(release(&apps, &app_id, 1).await.prod.revision, 60);
    assert_eq!(release(&apps, &app_id, 9).await.prod.revision, 41);
    assert_eq!(apps.raise_prod_revision(&app_id, 10).await.unwrap(), 60);
    assert_eq!(get_app(&apps, &app_id).await.prod_revision, 60);

    // --- control flags -------------------------------------------------------------------
    let flag = format!("test-flag-{tag}");
    assert_eq!(apps.get_control_flag(&flag).await.unwrap(), None);
    let set_at = DateTime::from_timestamp(now().timestamp(), 0).unwrap();
    apps.set_control_flag(&flag, set_at).await.unwrap();
    apps.set_control_flag(&flag, set_at + Duration::seconds(30))
        .await
        .unwrap();
    assert_eq!(
        apps.get_control_flag(&flag).await.unwrap(),
        Some(set_at),
        "the first setting is kept"
    );
    apps.clear_control_flag(&flag).await.unwrap();
    assert_eq!(apps.get_control_flag(&flag).await.unwrap(), None);

    // --- after a restore: every grant suspended ------------------------------------------
    let app_now = get_app(&apps, &app_id).await;
    let sg = format!("cf-sg-{tag}");
    apps.insert_confirmations(vec![confirmation(
        &sg,
        &app_now,
        ConfirmationKind::Grant,
        AppRole::Owner,
        None,
        None,
        15,
    )])
    .await
    .unwrap();
    apps.decide_confirmation(decide(
        &sg,
        &owner,
        true,
        &[],
        ConfirmEffect::Grants(vec![grant(&app_id, AccessScope::Prod, &viewer, &sg)]),
    ))
    .await
    .unwrap();
    let pending = format!("cf-pending-{tag}");
    apps.insert_confirmations(vec![confirmation(
        &pending,
        &get_app(&apps, &app_id).await,
        ConfirmationKind::Grant,
        AppRole::Owner,
        None,
        None,
        15,
    )])
    .await
    .unwrap();
    let (superseded, suspended) = apps.invalidate_authority(now(), "restored").await.unwrap();
    assert!(superseded >= 1);
    assert_eq!(
        apps.get_confirmation(&pending)
            .await
            .unwrap()
            .unwrap()
            .state,
        ConfirmationState::Superseded
    );
    assert!(suspended.iter().any(|g| g.app_id == app_id));
    let listed = apps.list_grants(&app_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(!listed[0].is_active(now()));
    assert_eq!(listed[0].suspended_reason.as_deref(), Some("restored"));
    // Confirming the same principal again lifts the suspension.
    let app_now = get_app(&apps, &app_id).await;
    let sg2 = format!("cf-sg2-{tag}");
    apps.insert_confirmations(vec![confirmation(
        &sg2,
        &app_now,
        ConfirmationKind::Grant,
        AppRole::Owner,
        None,
        None,
        15,
    )])
    .await
    .unwrap();
    apps.decide_confirmation(decide(
        &sg2,
        &owner,
        true,
        &[],
        ConfirmEffect::Grants(vec![grant(&app_id, AccessScope::Prod, &viewer, &sg2)]),
    ))
    .await
    .unwrap();
    let listed = apps.list_grants(&app_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].is_active(now()));

    // --- single-use tokens ----------------------------------------------------------------
    let token = format!("gateway-code:{tag}");
    let expires = now() + Duration::seconds(60);
    let uses = (0..4).map(|_| apps.use_token_once(&token, expires, now()));
    let firsts = join_all(uses)
        .await
        .into_iter()
        .filter(|r| *r.as_ref().unwrap())
        .count();
    assert_eq!(firsts, 1);
    assert!(!apps.use_token_once(&token, expires, now()).await.unwrap());
}

fn recorded(outcome: ObservedOutcome) -> ReleaseRecord {
    match outcome {
        ObservedOutcome::Recorded(r) => *r,
        other => panic!("not recorded: {other:?}"),
    }
}

#[tokio::test]
async fn memory_stores_conform() {
    let apps: Arc<dyn AppStore> = Arc::new(MemoryAppStore::new());
    app_store_conformance(apps.clone()).await;
    release_store_conformance(apps.clone()).await;
    disk_conformance(Arc::new(MemoryStore::new()), apps).await;
}

#[tokio::test]
async fn postgres_stores_conform() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let store = PgStore::connect_and_migrate(&url).await.unwrap();
    // Migrating twice, as every replica does at start, is a no-op.
    let again = PgStore::connect_and_migrate(&url).await.unwrap();
    let apps: Arc<dyn AppStore> = Arc::new(PgAppStore::from_pool(again.pool().clone()));
    app_store_conformance(apps.clone()).await;
    release_store_conformance(apps.clone()).await;
    disk_conformance(Arc::new(store), apps).await;
}
