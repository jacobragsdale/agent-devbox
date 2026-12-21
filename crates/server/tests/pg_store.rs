//! Use an isolated PostgreSQL database. Each run has a unique owner.
use agent_devbox_protocol::{compute_explicit_extend, compute_initial_lease};
use agent_devbox_server::store::{
    generate_workspace_id, AuditEventRecord, NewWorkspaceInput, PgStore, Store, StoreError,
};
use chrono::{Duration, Utc};
use futures_util::future::join_all;

#[tokio::test]
async fn concurrent_reservations_leases_and_audit_survive_reconnect() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let store = PgStore::connect_and_migrate(&url).await.unwrap();
    let owner = uuid::Uuid::new_v4().to_string();
    let now = chrono::DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap();
    let mut ids = vec![];
    for (batch, expected) in [2, 2, 1, 0].into_iter().enumerate() {
        let creates = (0..8).map(|n| {
            store.create_workspace_with_quota(
                NewWorkspaceInput {
                    id: generate_workspace_id(),
                    slug: format!("w-{batch}-{n}"),
                    owner_id: owner.clone(),
                    owner_upn: "bob@contoso.com".into(),
                    env_id: "fi/python-data".into(),
                    namespace: "adb-sbu-fi".into(),
                    pinned_digest: format!("contoso.azurecr.io/dev@sha256:{}", "a".repeat(64)),
                    repo_provider_id: None,
                    repo_url: None,
                    lease: compute_initial_lease(now, 10, 480),
                    host_pubkey: "fixture-public-key".into(),
                    secret_name: "test-host".into(),
                    app_id: None,
                },
                2,
                5,
            )
        });
        let mut successful = vec![];
        for result in join_all(creates).await {
            match result {
                Ok(ws) => successful.push(ws.id),
                Err(StoreError::QuotaExceeded(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(successful.len(), expected);
        let quota = store.quota_for_owner(&owner, 2, 5).await.unwrap();
        assert_eq!(quota.running_workspaces, expected as u32);
        assert_eq!(quota.total_workspaces, (ids.len() + expected) as u32);
        for id in successful {
            store.set_workspace_stopped(&id).await.unwrap();
            ids.push(id);
        }
    }
    let id = &ids[0];
    let ws = store
        .set_workspace_running(id, &owner, compute_initial_lease(now, 10, 480), 2)
        .await
        .unwrap();
    let (stop, hard) = store
        .heartbeat_extend(id, ws.generation, now, 30)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stop, now + Duration::minutes(30));
    let read = PgStore::connect_and_migrate(&url).await.unwrap();
    assert_eq!(
        read.get_workspace_by_id(id).await.unwrap().unwrap().stop_at,
        Some(stop)
    );
    let (stop, hard) = compute_explicit_extend(now + Duration::minutes(5), stop, hard, 90, 480);
    store.update_lease(id, stop, hard).await.unwrap();
    let new = store.upgrade_workspace(&ws, "new-digest").await.unwrap();
    assert!(store.upgrade_workspace(&ws, "stale").await.is_err());
    assert!(store
        .heartbeat_extend(id, ws.generation, now, 30)
        .await
        .unwrap()
        .is_none());
    let persisted = read.get_workspace_by_id(id).await.unwrap().unwrap();
    assert_eq!(persisted.generation, new.generation);
    assert_eq!(persisted.pinned_digest, "new-digest");
    assert_eq!(
        (persisted.stop_at, persisted.hard_end),
        (Some(stop), Some(hard))
    );
    let key = read.get_host_key(id).await.unwrap().unwrap();
    assert_eq!(
        (key.host_pubkey.as_str(), key.secret_name.as_str()),
        ("fixture-public-key", "test-host")
    );
    let event = AuditEventRecord::new(
        &owner,
        "bob@contoso.com",
        Some(id.clone()),
        "ws.extend",
        true,
        serde_json::json!({"minutes":90}),
    );
    store.record_audit(event.clone()).await.unwrap();
    assert!(read
        .list_audit_events(100)
        .await
        .unwrap()
        .iter()
        .any(|e| e.id == event.id && e.detail_json == event.detail_json && e.actor_id == owner));
}
