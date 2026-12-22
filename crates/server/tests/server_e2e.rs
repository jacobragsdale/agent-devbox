//! Sign-in, environment access and the routes that belong to no app.

mod common;

use std::sync::Arc;

use agent_devbox_protocol::{Catalog, EnvCheckResponse, Envelope};
use agent_devbox_server::api_routes::{api_router, ApiState};
use agent_devbox_server::auth::{
    sign_token, CachedDirectoryClient, StaticDevDirectory, DEV_BOB_PRINCIPAL_ID, DEV_BOB_UPN,
    DEV_CAROL_UPN, DEV_GROUP_FI_ID,
};
use agent_devbox_server::store::AuditEventRecord;
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use sqlx::{Connection, PgConnection};
use tower::ServiceExt;

const TEST_JWT_SECRET: &str = "test-jwt-secret-0123456789abcdef";

const CATALOG: &str = r#"
[[env]]
id = "fi/python-data"
sbu = "fi"
name = "Fixed Income"
description = "Small apps for Fixed Income."
owners = ["fi-platform@contoso.com"]

[env.access]
directory = "ad"
required_groups = [{ id = "11111111-1111-1111-1111-111111111111", name = "sg-fi-dev-data" }]
request_url = "https://access.contoso.internal/request/sg-fi-dev-data"
request_instructions = "Request sg-fi-dev-data."
"#;

struct TestHarness {
    api_state: ApiState,
    dev_dir: Arc<StaticDevDirectory>,
    router: Router,
}

impl TestHarness {
    async fn new(dev_auth: bool) -> Self {
        let dev_dir = Arc::new(StaticDevDirectory::seeded());
        let common::Db { store, apps, .. } = common::db().await;
        let api_state = ApiState {
            catalog: Arc::new(Catalog::from_toml_str(CATALOG).expect("valid test catalog")),
            store,
            directory: Arc::new(CachedDirectoryClient::with_default_ttl(dev_dir.clone())),
            jwt_secret: TEST_JWT_SECRET.to_string(),
            dev_auth,
            apps,
            source: Arc::new(agent_devbox_source::MemoryHost::new()),
            templates: Arc::new(agent_devbox_server::apps::templates::TemplateSet::default()),
            app_settings: agent_devbox_server::apps::AppSettings::default(),
        };
        Self {
            router: api_router(api_state.clone()),
            api_state,
            dev_dir,
        }
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn get(&self, uri: &str, user: &str) -> (StatusCode, Value) {
        let req = Request::get(uri).header("x-dev-user", user);
        self.send(req.body(Body::empty()).unwrap()).await
    }

    async fn env_check(&self, user: &str) -> EnvCheckResponse {
        let (st, val) = self.get("/api/v1/envs/fi/python-data/check", user).await;
        assert_eq!(st, StatusCode::OK);
        match serde_json::from_value(val).expect("valid envelope") {
            Envelope::Ok { data, .. } => data,
            Envelope::Err { error, .. } => panic!("unexpected error envelope: {error:?}"),
        }
    }
}

#[tokio::test]
async fn bob_allowed_and_carol_denied_with_request_url() {
    let h = TestHarness::new(true).await;
    let check = h.env_check(DEV_BOB_UPN).await;
    assert!(check.allowed);
    assert!(check.missing_groups.is_empty());

    let check = h.env_check(DEV_CAROL_UPN).await;
    assert!(!check.allowed);
    assert_eq!(check.missing_groups.len(), 1);
    assert_eq!(check.missing_groups[0].id, DEV_GROUP_FI_ID);
    assert_eq!(
        check.request_url,
        "https://access.contoso.internal/request/sg-fi-dev-data"
    );

    let (st, v) = h.get("/api/v1/envs", DEV_CAROL_UPN).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["data"]["envs"][0]["id"], "fi/python-data");
}

#[tokio::test]
async fn directory_outage_fails_closed_503_and_disabled_account_401() {
    let h = TestHarness::new(true).await;

    // Warm cache for Bob first
    let (st, _) = h.get("/api/v1/whoami", DEV_BOB_UPN).await;
    assert_eq!(st, StatusCode::OK);

    // Disable Bob and bypass cache via fresh lookup (simulating TTL expiry / revocation)
    h.dev_dir.set_enabled(DEV_BOB_PRINCIPAL_ID, false).await;
    let _ = h
        .api_state
        .directory
        .lookup_by_principal_id_fresh(DEV_BOB_PRINCIPAL_ID)
        .await;
    let (st, val) = h.get("/api/v1/whoami", DEV_BOB_UPN).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(val["error"]["code"], "unauthorized");

    // Directory outage fails closed with 503
    h.dev_dir
        .set_unavailable(Some("simulated AD timeout".to_string()))
        .await;
    let (st, val) = h.get("/api/v1/whoami", DEV_CAROL_UPN).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(val["error"]["code"], "directory_unavailable");
}

#[tokio::test]
async fn dev_auth_false_ignores_x_dev_user() {
    let h = TestHarness::new(false).await;
    let (st, val) = h.get("/api/v1/whoami", DEV_BOB_UPN).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(val["error"]["code"], "unauthorized");
}

#[tokio::test]
async fn pages_on_other_sites_and_bearer_tokens_get_nothing_from_the_api() {
    let h = TestHarness::new(true).await;
    // What a browser that signs in by itself would send for a page elsewhere.
    for origin in ["https://evil.example.org", "null"] {
        let req = Request::post("/api/v1/apps/lab/save")
            .header("x-dev-user", DEV_BOB_UPN)
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        assert_eq!(h.send(req).await.0, StatusCode::FORBIDDEN, "{origin}");
    }
    // No token the API signs for something else signs a person in.
    let token = sign_token(
        TEST_JWT_SECRET,
        "user",
        Utc::now() + Duration::minutes(5),
        json!({ "sub": DEV_BOB_PRINCIPAL_ID }),
    );
    let req = Request::get("/api/v1/whoami")
        .header("authorization", format!("Bearer {}", token.unwrap()))
        .body(Body::empty())
        .unwrap();
    assert_eq!(h.send(req).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn audit_events_survive_a_reconnect() {
    let db = common::db().await;
    let detail = json!({ "minutes": 90 });
    let event = AuditEventRecord::new("bob", "bob@contoso.com", "app.save", true, detail);
    db.store.record_audit(event.clone()).await.unwrap();
    let again = common::open(&db.url).await.store;
    let events = again.list_audit_events(100).await.unwrap();
    assert!(events
        .iter()
        .any(|e| e.id == event.id && e.detail_json == event.detail_json && e.actor_id == "bob"));
}

/// A database from before migration 5, with a workspace and a writer session in it, keeps its
/// apps and audit events.
#[tokio::test]
async fn upgrading_drops_workspaces_and_keeps_apps_and_audit_events() {
    let url = common::create("").await;
    let mut old = PgConnection::connect(&url).await.unwrap();
    for sql in [
        include_str!("../migrations/0001_initial.sql"),
        include_str!("../migrations/0002_apps.sql"),
        include_str!("../migrations/0003_apps_release.sql"),
        include_str!("../migrations/0004_apps_hardening.sql"),
        include_str!("fixtures/before_0005.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&mut old).await.unwrap();
    }
    let db = common::open(&url).await;
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.columns WHERE table_schema = 'public' \
         AND (table_name IN ('workspaces', 'workspace_host_keys') \
              OR column_name LIKE 'editor_session%' OR column_name = 'workspace_id')",
    )
    .fetch_one(db.store.pool())
    .await
    .unwrap();
    assert_eq!(left, 0);
    let app = db.apps.get_app("oldapp000001").await.unwrap().unwrap();
    assert_eq!(app.slug, "tracker");
    let events = db.store.list_audit_events(10).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].action, "ws.up");
}
