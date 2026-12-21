mod common;

use std::sync::Arc;
use std::time::Duration;

use agent_devbox_protocol::{
    Catalog, EnvCheckResponse, Envelope, ErrorCode, SshCertResponse, TunnelTicketResponse,
    WorkspaceRuntimeStatus, WorkspaceUpResponse,
};
use agent_devbox_server::api_routes::{api_router, ApiState};
use agent_devbox_server::auth::{
    sign_token, CachedDirectoryClient, PodClaims, StaticDevDirectory, DEV_BOB_PRINCIPAL_ID,
    DEV_BOB_UPN, DEV_CAROL_UPN, DEV_GROUP_FI_ID, POD_TOKEN,
};
use agent_devbox_server::reconciler::{reconcile_once, revocation_sweep_once};
use agent_devbox_server::runtime::{MemoryRuntime, RuntimeCall};
use agent_devbox_server::skills::SkillCache;
use agent_devbox_server::ssh_ca::{generate_host_keypair, SshCa, DEFAULT_USER_CERT_TTL_SECS};
use agent_devbox_server::store::Store;
use agent_devbox_server::tunnel::{tunnel_router, TunnelState};
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use bytes::Bytes;
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use ssh_key::certificate::CertType;
use ssh_key::{Certificate, PublicKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;

const TEST_JWT_SECRET: &str = "test-jwt-secret-0123456789abcdef";
const TEST_TICKET_SECRET: &str = "test-ticket-secret-0123456789abcdef";
const TEST_INTERNAL_SECRET: &str = "test-internal-secret-abcdef0123456789";

fn sample_catalog(skill_digest: &str) -> Catalog {
    let raw = format!(
        r#"
[[env]]
id = "fi/python-data"
sbu = "fi"
namespace = "adb-sbu-fi"
name = "Fixed Income Python Data"
description = "Python 3.12 with uv and FI data API client."
image = "contoso.azurecr.io/devbox-envs/fi-python@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
packages = ["fi-core", "fi-datasets"]
owners = ["fi-platform@contoso.com"]

[env.access]
directory = "ad"
required_groups = [
  {{ id = "11111111-1111-1111-1111-111111111111", name = "sg-fi-dev-data" }}
]
request_url = "https://access.contoso.internal/request/sg-fi-dev-data"
request_instructions = "Request sg-fi-dev-data."

[env.data]
tier = "api"
classification = "internal_dev"
read_only = true
owner = "fi-data@contoso.com"
attestation = "Read-only FI dev dataset catalog."

[env.skills]
install = [
  {{ id = "official/agent-devbox-workspace", digest = "{skill_digest}" }}
]

[env.egress]
internal_pypi = true
allowed_cidrs = ["10.20.40.0/24"]

[env.runtime]
cpu = "2"
memory = "4Gi"
disk_gb = 20
default_lease_minutes = 120
max_lease_minutes = 480
"#
    );
    Catalog::from_toml_str(&raw).expect("valid test catalog")
}

fn authenticated(url: &str, ticket: &str) -> Request<()> {
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {ticket}").parse().unwrap());
    req
}

struct TestHarness {
    api_state: ApiState,
    tunnel_state: TunnelState,
    dev_dir: Arc<StaticDevDirectory>,
    runtime: Arc<MemoryRuntime>,
    store: Store,
    skills: Arc<SkillCache>,
    ssh_ca: Arc<SshCa>,
    router: Router,
    server_addr: std::net::SocketAddr,
}

impl TestHarness {
    async fn new(dev_auth: bool) -> Self {
        let skills = Arc::new(SkillCache::new(None));
        let skill_digest = skills
            .insert_fixture(
                "official/agent-devbox-workspace",
                Bytes::from_static(b"PK\x03\x04dummy-skill-archive"),
            )
            .await;
        let catalog = Arc::new(sample_catalog(&skill_digest));
        let dev_dir = Arc::new(StaticDevDirectory::seeded());
        let cached_dir = Arc::new(CachedDirectoryClient::with_default_ttl(dev_dir.clone()));
        let common::Db { store, apps, .. } = common::db().await;
        let runtime = Arc::new(MemoryRuntime::new());
        let ssh_ca = Arc::new(SshCa::generate().unwrap());

        let mut api_state = ApiState {
            catalog,
            store: store.clone(),
            directory: cached_dir,
            runtime: runtime.clone(),
            ssh_ca: ssh_ca.clone(),
            skills: skills.clone(),
            jwt_secret: TEST_JWT_SECRET.to_string(),
            ticket_secret: TEST_TICKET_SECRET.to_string(),
            internal_secret: TEST_INTERNAL_SECRET.to_string(),
            dev_auth,
            tunnel_public_ws_url: String::new(),
            tunnel_internal_url: String::new(),
            max_running_per_user: 2,
            max_total_per_user: 5,
            heartbeat_extension_minutes: 30,
            http_client: reqwest::Client::new(),
            apps,
            source: Arc::new(agent_devbox_source::MemoryHost::new()),
            templates: Arc::new(agent_devbox_server::apps::templates::TemplateSet::default()),
            app_settings: agent_devbox_server::apps::AppSettings::default(),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();
        api_state.tunnel_public_ws_url = format!("ws://{server_addr}/api/v1/tunnel/ws");
        api_state.tunnel_internal_url = format!("http://{server_addr}");

        let tunnel_state = TunnelState::new(
            TEST_TICKET_SECRET.to_string(),
            TEST_INTERNAL_SECRET.to_string(),
            format!("http://{server_addr}"),
            Duration::from_secs(60),
        );

        let router = api_router(api_state.clone()).merge(tunnel_router(tunnel_state.clone()));
        let serve_router = router.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, serve_router).await;
        });

        Self {
            api_state,
            tunnel_state,
            dev_dir,
            runtime,
            store,
            skills,
            ssh_ca,
            router,
            server_addr,
        }
    }

    async fn send_json(
        &self,
        method: &str,
        uri: &str,
        user: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if !user.is_empty() {
            builder = builder.header("x-dev-user", user);
        }
        let body = if let Some(v) = body {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        } else {
            Body::empty()
        };
        let req = builder.body(body).unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let val: Value = serde_json::from_slice(&bytes).unwrap();
        (status, val)
    }

    fn unwrap_ok<T: DeserializeOwned>(val: Value) -> T {
        let env: Envelope<T> = serde_json::from_value(val).expect("valid envelope");
        match env {
            Envelope::Ok { data, .. } => data,
            Envelope::Err { error, .. } => panic!("unexpected error envelope: {error:?}"),
        }
    }
}

#[tokio::test]
async fn bob_allowed_and_carol_denied_with_request_url() {
    let h = TestHarness::new(true).await;

    // Bob allowed on env check
    let (st, val) = h
        .send_json(
            "GET",
            "/api/v1/envs/fi/python-data/check",
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let check: EnvCheckResponse = TestHarness::unwrap_ok(val);
    assert!(check.allowed);
    assert!(check.missing_groups.is_empty());

    // Carol denied on env check with missing group + request URL
    let (st, val) = h
        .send_json(
            "GET",
            "/api/v1/envs/fi/python-data/check",
            DEV_CAROL_UPN,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let check: EnvCheckResponse = TestHarness::unwrap_ok(val);
    assert!(!check.allowed);
    assert_eq!(check.missing_groups.len(), 1);
    assert_eq!(check.missing_groups[0].id, DEV_GROUP_FI_ID);
    assert_eq!(
        check.request_url,
        "https://access.contoso.internal/request/sg-fi-dev-data"
    );

    // Bob succeeds on ws up
    let (st, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "bob-ws" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let up: WorkspaceUpResponse = TestHarness::unwrap_ok(val);
    assert!(up.created);
    assert_eq!(up.workspace.name, "bob-ws");

    // Carol denied on ws up (HTTP 403 with request_url in details)
    let (st, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_CAROL_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "carol-ws" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(val["error"]["code"], "access_denied");
    assert_eq!(
        val["error"]["details"]["request_url"],
        "https://access.contoso.internal/request/sg-fi-dev-data"
    );
}

#[tokio::test]
async fn directory_outage_fails_closed_503_and_disabled_account_401() {
    let h = TestHarness::new(true).await;

    // Warm cache for Bob first
    let (st, _) = h
        .send_json("GET", "/api/v1/whoami", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK);

    // Disable Bob and bypass cache via fresh lookup (simulating TTL expiry / revocation)
    h.dev_dir.set_enabled(DEV_BOB_PRINCIPAL_ID, false).await;
    let _ = h
        .api_state
        .directory
        .lookup_by_principal_id_fresh(DEV_BOB_PRINCIPAL_ID)
        .await;
    let (st, val) = h
        .send_json("GET", "/api/v1/whoami", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(val["error"]["code"], "unauthorized");

    // Directory outage fails closed with 503
    h.dev_dir
        .set_unavailable(Some("simulated AD timeout".to_string()))
        .await;
    let (st, val) = h
        .send_json("GET", "/api/v1/whoami", DEV_CAROL_UPN, None)
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(val["error"]["code"], "directory_unavailable");
}

#[tokio::test]
async fn dev_auth_false_ignores_x_dev_user() {
    let h = TestHarness::new(false).await;
    let (st, val) = h
        .send_json("GET", "/api/v1/whoami", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(val["error"]["code"], "unauthorized");
}

#[tokio::test]
async fn enforces_max_2_running_and_max_5_total_quotas() {
    let h = TestHarness::new(true).await;

    // Create 2 running workspaces (allowed)
    for name in ["ws-1", "ws-2"] {
        let (st, _) = h
            .send_json(
                "POST",
                "/api/v1/workspaces",
                DEV_BOB_UPN,
                Some(json!({ "env_id": "fi/python-data", "name": name })),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "creating {name} should succeed");
    }

    // 3rd running workspace blocked by max_running_per_user=2
    let (st, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "ws-3" })),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(val["error"]["code"], "quota_exceeded");

    // Stop ws-1 & ws-2, create ws-3, ws-4, stop ws-3, create ws-5 (total=5)
    for stop_name in ["ws-1", "ws-2"] {
        let (st, _) = h
            .send_json(
                "POST",
                &format!("/api/v1/workspaces/{stop_name}/stop"),
                DEV_BOB_UPN,
                None,
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    for name in ["ws-3", "ws-4"] {
        let (st, _) = h
            .send_json(
                "POST",
                "/api/v1/workspaces",
                DEV_BOB_UPN,
                Some(json!({ "env_id": "fi/python-data", "name": name })),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, _) = h
        .send_json("POST", "/api/v1/workspaces/ws-3/stop", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "ws-5" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 6th workspace blocked by max_total_per_user=5
    let (st, _) = h
        .send_json("POST", "/api/v1/workspaces/ws-4/stop", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "ws-6" })),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(val["error"]["code"], "quota_exceeded");
}

#[tokio::test]
async fn signs_real_openssh_user_cert_scoped_to_single_principal() {
    let h = TestHarness::new(true).await;
    let (_, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "cert-ws" })),
        )
        .await;
    let up: WorkspaceUpResponse = TestHarness::unwrap_ok(val);
    let (_priv_pem, user_pub) = generate_host_keypair().unwrap();

    let (st, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces/cert-ws/ssh-cert",
            DEV_BOB_UPN,
            Some(json!({ "public_key": user_pub })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let cert_resp: SshCertResponse = TestHarness::unwrap_ok(val);
    let expected_principal = format!("ws-{}-g{}", up.workspace.id, up.workspace.generation);
    assert_eq!(cert_resp.principal, expected_principal);

    let parsed = Certificate::from_openssh(&cert_resp.certificate).unwrap();
    assert_eq!(parsed.cert_type(), CertType::User);
    assert_eq!(parsed.valid_principals(), &[expected_principal]);
    assert_eq!(
        parsed.valid_before() - parsed.valid_after(),
        DEFAULT_USER_CERT_TTL_SECS
    );
    assert!(parsed.extensions().contains_key("permit-pty"));
    assert!(parsed.extensions().contains_key("permit-port-forwarding"));
    assert!(!parsed.extensions().contains_key("permit-agent-forwarding"));
    assert!(!parsed.extensions().contains_key("permit-X11-forwarding"));

    let ca_pub = PublicKey::from_openssh(h.ssh_ca.public_key_openssh()).unwrap();
    let fp = ca_pub.fingerprint(ssh_key::HashAlg::Sha256);
    parsed
        .validate(std::slice::from_ref(&fp))
        .expect("cert must validate against server CA");
}

#[tokio::test]
async fn tunnel_rejects_origin_replay_relays_bytes_and_never_auto_wakes() {
    let h = TestHarness::new(true).await;

    // Spin up a local echo TCP server standing in for pod sshd :2222.
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = echo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    // Create workspace and point MemoryRuntime at our mock TCP echo server.
    let (_, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "tun-ws" })),
        )
        .await;
    let up: WorkspaceUpResponse = TestHarness::unwrap_ok(val);
    h.runtime.set_pod_addr(&up.workspace.id, echo_addr).await;

    // Request tunnel ticket
    let (st, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces/tun-ws/tunnel-ticket",
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ticket: TunnelTicketResponse = TestHarness::unwrap_ok(val);

    // 1. Valid CLI connection relays raw binary bytes cleanly.
    let (mut ws_stream, _) = connect_async(authenticated(&ticket.tunnel_ws_url, &ticket.ticket))
        .await
        .expect("tunnel should connect");
    ws_stream
        .send(WsMessage::Binary(Bytes::from_static(b"SSH-2.0-test\r\n")))
        .await
        .unwrap();
    let echoed = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        echoed,
        WsMessage::Binary(Bytes::from_static(b"SSH-2.0-test\r\n"))
    );

    // 2. Browser Origin header MUST be rejected with HTTP 403!
    let (_, body) = h
        .send_json(
            "POST",
            "/api/v1/workspaces/tun-ws/tunnel-ticket",
            DEV_BOB_UPN,
            None,
        )
        .await;
    let fresh: TunnelTicketResponse = TestHarness::unwrap_ok(body);
    let mut origin_req = authenticated(&fresh.tunnel_ws_url, &fresh.ticket);
    origin_req
        .headers_mut()
        .insert("Origin", "https://evil.example.com".parse().unwrap());
    let origin_err = connect_async(origin_req).await.unwrap_err();
    match origin_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(String::from_utf8_lossy(resp.body().as_deref().unwrap())
                .contains("browser Origin forbidden"));
        }
        other => panic!("expected HTTP 403 for Origin header, got {other:?}"),
    }

    // 3. Replaying the same single-use ticket must also fail.
    let replay_err = connect_async(authenticated(&ticket.tunnel_ws_url, &ticket.ticket))
        .await
        .unwrap_err();
    match replay_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert!(String::from_utf8_lossy(resp.body().as_deref().unwrap())
                .contains("already been used"));
        }
        other => panic!("expected HTTP 401 for replayed ticket, got {other:?}"),
    }

    // 4. Stopping the workspace closes the live tunnel, and tunnel-ticket refuses to auto-wake!
    let (st, _) = h
        .send_json("POST", "/api/v1/workspaces/tun-ws/stop", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK);

    let closed_msg = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
        .await
        .expect("live socket must close immediately on stop");
    assert!(matches!(closed_msg, Some(Ok(WsMessage::Close(_))) | None));

    let (st, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces/tun-ws/tunnel-ticket",
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(
        val["error"]["code"],
        serde_json::to_value(ErrorCode::WorkspaceStopped).unwrap()
    );
}

#[tokio::test]
async fn revocation_sweep_closes_live_tunnel_and_reaper_stops_expired_lease() {
    let h = TestHarness::new(true).await;

    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = echo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 || sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    // Create workspace 1 for Bob and connect a live tunnel.
    let (_, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "rev-ws" })),
        )
        .await;
    let up: WorkspaceUpResponse = TestHarness::unwrap_ok(val);
    let ws_id = up.workspace.id;
    h.runtime.set_pod_addr(&ws_id, echo_addr).await;

    let (_, tval) = h
        .send_json(
            "POST",
            "/api/v1/workspaces/rev-ws/tunnel-ticket",
            DEV_BOB_UPN,
            None,
        )
        .await;
    let ticket: TunnelTicketResponse = TestHarness::unwrap_ok(tval);
    let (mut ws_stream, _) = connect_async(authenticated(&ticket.tunnel_ws_url, &ticket.ticket))
        .await
        .unwrap();

    // Confirm tunnel is active and registered.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.tunnel_state.active_session_count(&ws_id).await, 1);

    // Remove Bob from sg-fi-dev-data and run revocation sweep.
    h.dev_dir
        .remove_group(DEV_BOB_PRINCIPAL_ID, DEV_GROUP_FI_ID)
        .await;
    let rev = revocation_sweep_once(&h.api_state).await;
    assert_eq!(rev.revoked, 1);

    // Live WebSocket must close immediately!
    let msg = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
        .await
        .expect("live tunnel must close immediately on AD group revocation");
    assert!(matches!(msg, Some(Ok(WsMessage::Close(_))) | None));
    assert_eq!(
        h.runtime.get_state(&ws_id).await.unwrap().status,
        WorkspaceRuntimeStatus::Stopped
    );

    // Restore Bob's group (and refresh the 60s directory cache), wake workspace, and test lease reaper.
    h.dev_dir
        .upsert_user(agent_devbox_server::auth::CallerIdentity {
            principal_id: DEV_BOB_PRINCIPAL_ID.to_string(),
            upn: DEV_BOB_UPN.to_string(),
            display_name: "Bob Builder".to_string(),
            directory: agent_devbox_protocol::DirectoryKind::Ad,
            enabled: true,
            groups: vec![agent_devbox_protocol::GroupRef {
                id: DEV_GROUP_FI_ID.to_string(),
                name: "sg-fi-dev-data".to_string(),
            }],
        })
        .await;
    let _ = h
        .api_state
        .directory
        .lookup_by_principal_id_fresh(DEV_BOB_PRINCIPAL_ID)
        .await;
    let (st, _) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "rev-ws" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Advance clock past hard_end -> reaper scales pod down!
    let future = Utc::now() + ChronoDuration::hours(9);
    let rec = reconcile_once(&h.api_state, future).await;
    assert_eq!(rec.reaped_expired, 1);
    let rt = h.runtime.get_state(&ws_id).await.unwrap();
    assert_eq!(rt.status, WorkspaceRuntimeStatus::Stopped);
    assert_eq!(rt.scale_to_zero_calls, 2);

    // Confirm audit trail recorded both events.
    let audits = h.store.list_audit_events(50).await.unwrap();
    assert!(audits.iter().any(|a| a.action == "ws.revoked"));
    assert!(audits.iter().any(|a| a.action == "ws.reap_expired"));

    // Keep fields referenced so clippy stays quiet.
    let _ = h.skills;
    let _ = h.server_addr;
}

#[tokio::test]
async fn pod_skill_endpoint_serves_pinned_and_blocks_unlisted_skills() {
    let h = TestHarness::new(true).await;

    let (_, val) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": "skill-ws" })),
        )
        .await;
    let up: WorkspaceUpResponse = TestHarness::unwrap_ok(val);
    let pod_tok = h
        .runtime
        .get_state(&up.workspace.id)
        .await
        .unwrap()
        .workspace_token;

    // Pinned skill succeeds
    let req = Request::builder()
        .method("GET")
        .uri("/api/v1/pod/skills/official/agent-devbox-workspace")
        .header("authorization", format!("Bearer {pod_tok}"))
        .body(Body::empty())
        .unwrap();
    let resp = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(body.as_ref(), b"PK\x03\x04dummy-skill-archive");

    // Unlisted cross-SBU skill is denied (403)
    let req = Request::builder()
        .method("GET")
        .uri("/api/v1/pod/skills/risk/secret-skill")
        .header("authorization", format!("Bearer {pod_tok}"))
        .body(Body::empty())
        .unwrap();
    let resp = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn upgrade_rotates_principals_preserves_host_and_never_wakes_stopped_workspace() {
    let mut h = TestHarness::new(true).await;
    let (_, body) = h
        .send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({"env_id":"fi/python-data","name":"lab"})),
        )
        .await;
    let ws = TestHarness::unwrap_ok::<WorkspaceUpResponse>(body).workspace;
    let digest = format!("contoso.azurecr.io/dev@sha256:{}", "a".repeat(64));
    Arc::make_mut(&mut h.api_state.catalog).envs[0].image = digest.clone();
    h.router = api_router(h.api_state.clone());
    let url = "/api/v1/workspaces/lab/upgrade";
    // Prove a live connection works before rotating the generation.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    h.runtime
        .set_pod_addr(&ws.id, listener.local_addr().unwrap())
        .await;
    let (_, ticket) = h
        .send_json(
            "POST",
            "/api/v1/workspaces/lab/tunnel-ticket",
            DEV_BOB_UPN,
            None,
        )
        .await;
    let ticket: TunnelTicketResponse = TestHarness::unwrap_ok(ticket);
    let (mut socket, _) = connect_async(authenticated(&ticket.tunnel_ws_url, &ticket.ticket))
        .await
        .unwrap();
    let (mut peer, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    peer.write_all(b"running").await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(3), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first, WsMessage::Binary(Bytes::from_static(b"running")));

    let (_, body) = h.send_json("POST", url, DEV_BOB_UPN, None).await;
    let next = TestHarness::unwrap_ok::<agent_devbox_protocol::WorkspaceUpgradeResponse>(body);
    let closed = tokio::time::timeout(Duration::from_secs(3), socket.next())
        .await
        .unwrap();
    assert!(
        matches!(closed, Some(Ok(WsMessage::Close(Some(frame)))) if u16::from(frame.code) == 1008)
    );
    assert_eq!(
        h.send_json("POST", url, DEV_CAROL_UPN, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(next.previous_digest, ws.pinned_digest);
    assert_eq!(next.workspace.pinned_digest, digest);
    assert_eq!(next.workspace.generation, ws.generation + 1);
    assert_eq!(next.workspace.host_public_key, ws.host_public_key);
    let runtime = h.runtime.get_state(&ws.id).await.unwrap();
    assert_eq!(runtime.authorized_principal, next.workspace.ssh_principal);
    assert_eq!(runtime.scale_to_zero_calls, 1);
    assert_eq!(runtime.delete_calls, 0);
    assert!(h
        .store
        .list_audit_events(10)
        .await
        .unwrap()
        .iter()
        .any(|e| e.action == "ws.upgrade" && e.allowed));
    h.send_json("POST", "/api/v1/workspaces/lab/stop", DEV_BOB_UPN, None)
        .await;
    let (_, body) = h.send_json("POST", url, DEV_BOB_UPN, None).await;
    let stopped = TestHarness::unwrap_ok::<agent_devbox_protocol::WorkspaceUpgradeResponse>(body);
    assert_eq!(stopped.workspace.status, WorkspaceRuntimeStatus::Stopped);
}

impl TestHarness {
    async fn up(&self, name: &str) -> (StatusCode, Value) {
        self.send_json(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": "fi/python-data", "name": name })),
        )
        .await
    }

    async fn record(&self, name: &str) -> Option<agent_devbox_server::store::WorkspaceRecord> {
        self.store
            .get_workspace_for_owner(DEV_BOB_PRINCIPAL_ID, name)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_stop_that_fails_is_reported_and_tried_again() {
    let h = TestHarness::new(true).await;
    let up: WorkspaceUpResponse = TestHarness::unwrap_ok(h.up("lab").await.1);
    let id = up.workspace.id;
    h.runtime.set_failing(&[RuntimeCall::Stop]);
    let (st, val) = h
        .send_json("POST", "/api/v1/workspaces/lab/stop", DEV_BOB_UPN, None)
        .await;
    assert!(st.is_server_error(), "{st} {val}");
    let running = agent_devbox_protocol::WorkspaceDesiredState::Running;
    assert_eq!(h.record("lab").await.unwrap().desired_state, running);

    // The reaper keeps trying until the pod is really scaled down.
    let later = Utc::now() + ChronoDuration::hours(9);
    assert_eq!(reconcile_once(&h.api_state, later).await.reaped_expired, 0);
    assert_eq!(h.record("lab").await.unwrap().desired_state, running);
    h.runtime.set_failing(&[]);
    assert_eq!(reconcile_once(&h.api_state, later).await.reaped_expired, 1);
    assert_ne!(h.record("lab").await.unwrap().desired_state, running);
    assert_eq!(
        h.runtime.get_state(&id).await.unwrap().status,
        WorkspaceRuntimeStatus::Stopped
    );

    // So does the revocation sweep.
    h.up("lab").await;
    h.runtime.set_failing(&[RuntimeCall::Stop]);
    h.dev_dir
        .remove_group(DEV_BOB_PRINCIPAL_ID, DEV_GROUP_FI_ID)
        .await;
    assert_eq!(revocation_sweep_once(&h.api_state).await.revoked, 0);
    h.runtime.set_failing(&[]);
    assert_eq!(revocation_sweep_once(&h.api_state).await.revoked, 1);
}

#[tokio::test]
async fn a_failed_create_leaves_no_disk_without_a_record() {
    let h = TestHarness::new(true).await;
    h.runtime.set_failing(&[RuntimeCall::Start]);
    assert!(h.up("lab").await.0.is_server_error());
    assert!(h.record("lab").await.is_none());

    // When the clean-up fails too, the record stays, so its owner can delete it.
    h.runtime
        .set_failing(&[RuntimeCall::Start, RuntimeCall::Delete]);
    assert!(h.up("lab").await.0.is_server_error());
    assert!(h.record("lab").await.is_some());
    h.runtime.set_failing(&[]);
    let (st, val) = h
        .send_json("DELETE", "/api/v1/workspaces/lab", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK, "{val}");
    assert!(h.record("lab").await.is_none());
}

#[tokio::test]
async fn up_starts_a_running_workspace_whose_pod_is_gone() {
    let h = TestHarness::new(true).await;
    let first: WorkspaceUpResponse = TestHarness::unwrap_ok(h.up("lab").await.1);
    let id = first.workspace.id;
    h.runtime.lose(&id).await;
    // Just started: another request may still be creating the pod.
    h.up("lab").await;
    assert!(h.runtime.get_state(&id).await.is_none());

    sqlx::query("UPDATE workspaces SET started_at = started_at - interval '5 minutes'")
        .execute(h.store.pool())
        .await
        .unwrap();
    // Two callers find it gone at the same time, and one of them starts it.
    let (again, other) = tokio::join!(h.up("lab"), h.up("lab"));
    let again: WorkspaceUpResponse = TestHarness::unwrap_ok(again.1);
    let other: WorkspaceUpResponse = TestHarness::unwrap_ok(other.1);
    assert_eq!(again.workspace.generation, other.workspace.generation);
    assert!(!again.created);
    assert_eq!(again.workspace.generation, first.workspace.generation + 1);
    // Its Secret was lost with the pod, so it has a new host key, and the client is told.
    assert_ne!(
        again.workspace.host_public_key,
        first.workspace.host_public_key
    );
    let pod = h.runtime.get_state(&id).await.unwrap();
    let key = ssh_key::PrivateKey::from_openssh(&pod.host_private_key).unwrap();
    let public = PublicKey::from_openssh(&again.workspace.host_public_key).unwrap();
    assert_eq!(key.public_key().key_data(), public.key_data());
}

#[tokio::test]
async fn pages_on_other_sites_and_the_relays_key_get_nothing_from_the_api() {
    let h = TestHarness::new(true).await;
    let up: WorkspaceUpResponse = TestHarness::unwrap_ok(h.up("lab").await.1);
    let status = |req: Request<Body>| {
        let router = h.router.clone();
        async move { router.oneshot(req).await.unwrap().status() }
    };
    // What a browser that signs in by itself would send for a page elsewhere.
    for origin in ["https://evil.example.org", "null"] {
        let req = Request::post("/api/v1/workspaces/lab/stop")
            .header("x-dev-user", DEV_BOB_UPN)
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(req).await, StatusCode::FORBIDDEN, "{origin}");
    }
    let pod_status = |secret: &str, kind: &str| {
        let claims = PodClaims {
            ws_id: up.workspace.id.clone(),
            generation: up.workspace.generation,
        };
        let expires = Some(Utc::now() + ChronoDuration::minutes(5));
        let token = sign_token(secret, kind, expires, claims).unwrap();
        status(
            Request::get("/api/v1/pod/status")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    assert_eq!(pod_status(TEST_JWT_SECRET, POD_TOKEN).await, StatusCode::OK);
    assert_eq!(
        pod_status(TEST_TICKET_SECRET, POD_TOKEN).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        pod_status(TEST_JWT_SECRET, "user").await,
        StatusCode::UNAUTHORIZED
    );
    // No bearer token signs a person in.
    let token = sign_token(
        TEST_JWT_SECRET,
        "user",
        None,
        json!({ "sub": DEV_BOB_PRINCIPAL_ID }),
    );
    let req = Request::get("/api/v1/whoami")
        .header("authorization", format!("Bearer {}", token.unwrap()))
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(req).await, StatusCode::UNAUTHORIZED);
}
