use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_devbox_protocol::{
    DataClassification, DataTier, DirectoryKind, EnvCheckResponse, EnvListResponse, EnvSummary,
    Envelope, ErrorCode, ExitCode, GroupRef, QuotaSummary, SshCertRequest, SshCertResponse,
    TunnelTicketResponse, WhoamiResponse, WorkspaceDesiredState, WorkspaceListResponse,
    WorkspaceRuntimeStatus, WorkspaceUpRequest, WorkspaceUpResponse, WorkspaceView,
};
use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use ssh_key::certificate::Builder as CertBuilder;
use ssh_key::{Algorithm, PrivateKey, PublicKey};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Mutex;

const WS_ID: &str = "01j9x7k2ab";
const WS_NAME: &str = "fi-demo";

struct MockState {
    base_ws_url: String,
    ca_key: PrivateKey,
    host_pub: String,
    workspaces: Mutex<HashMap<String, WorkspaceView>>,
    poll_count: AtomicUsize,
    cert_calls: AtomicUsize,
    ws_saw_origin: AtomicBool,
    ws_ticket_ok: AtomicBool,
}

impl MockState {
    fn new(addr: SocketAddr) -> Self {
        let ca_key = PrivateKey::random(&mut rand::rngs::OsRng, Algorithm::Ed25519).unwrap();
        let host_key = PrivateKey::random(&mut rand::rngs::OsRng, Algorithm::Ed25519).unwrap();
        let host_pub = host_key.public_key().to_openssh().unwrap();
        Self {
            base_ws_url: format!("ws://{addr}/api/v1/tunnel/ws"),
            ca_key,
            host_pub,
            workspaces: Mutex::new(HashMap::new()),
            poll_count: AtomicUsize::new(0),
            cert_calls: AtomicUsize::new(0),
            ws_saw_origin: AtomicBool::new(false),
            ws_ticket_ok: AtomicBool::new(false),
        }
    }
}

async fn healthz() -> &'static str {
    "ok"
}

async fn whoami() -> Json<Envelope<WhoamiResponse>> {
    Json(Envelope::ok(WhoamiResponse {
        principal_id: "user-0001".into(),
        upn: "alice@contoso.com".into(),
        display_name: "Alice".into(),
        directory: DirectoryKind::Ad,
        groups: vec![GroupRef {
            id: "11111111-1111-1111-1111-111111111111".into(),
            name: "sg-fi-dev-data".into(),
        }],
        quota: QuotaSummary {
            running_workspaces: 0,
            max_running_workspaces: 2,
            total_workspaces: 0,
            max_total_workspaces: 5,
        },
        checked_at: Utc::now(),
    }))
}

async fn env_list() -> Json<Envelope<EnvListResponse>> {
    Json(Envelope::ok(EnvListResponse {
        envs: vec![
            EnvSummary {
                id: "fi/python-data".into(),
                sbu: "fi".into(),
                name: "FI Python Data".into(),
                description: "Python data env".into(),
                packages: vec!["polars".into()],
                data_tier: DataTier::Api,
                data_classification: DataClassification::InternalDev,
                default_lease_minutes: 120,
                max_lease_minutes: 480,
            },
            EnvSummary {
                id: "risk/restricted".into(),
                sbu: "risk".into(),
                name: "Risk Restricted".into(),
                description: "Restricted risk env".into(),
                packages: vec!["pandas".into()],
                data_tier: DataTier::ServiceAccount,
                data_classification: DataClassification::RestrictedRo,
                default_lease_minutes: 120,
                max_lease_minutes: 480,
            },
        ],
    }))
}

async fn env_check(
    AxumPath((sbu, name)): AxumPath<(String, String)>,
) -> Json<Envelope<EnvCheckResponse>> {
    let env_id = format!("{sbu}/{name}");
    if sbu == "fi" {
        Json(Envelope::ok(EnvCheckResponse {
            env_id,
            allowed: true,
            directory: DirectoryKind::Ad,
            matched_groups: vec![GroupRef {
                id: "11111111-1111-1111-1111-111111111111".into(),
                name: "sg-fi-dev-data".into(),
            }],
            missing_groups: vec![],
            request_url: "https://access.contoso.internal/request/sg-fi-dev-data".into(),
            request_instructions: "Already a member.".into(),
            checked_at: Utc::now(),
        }))
    } else {
        Json(Envelope::ok(EnvCheckResponse {
            env_id,
            allowed: false,
            directory: DirectoryKind::Ad,
            matched_groups: vec![],
            missing_groups: vec![GroupRef {
                id: "22222222-2222-2222-2222-222222222222".into(),
                name: "sg-risk-dev".into(),
            }],
            request_url: "https://access.contoso.internal/request/sg-risk-dev".into(),
            request_instructions: "Request sg-risk-dev access.".into(),
            checked_at: Utc::now(),
        }))
    }
}

async fn ws_up(
    State(state): State<Arc<MockState>>,
    Json(req): Json<WorkspaceUpRequest>,
) -> Json<Envelope<WorkspaceUpResponse>> {
    let mut map = state.workspaces.lock().await;
    let now = Utc::now();
    let (ws, created) = if let Some(existing) = map.get_mut(WS_ID) {
        existing.desired_state = WorkspaceDesiredState::Running;
        existing.status = WorkspaceRuntimeStatus::Running;
        (existing.clone(), false)
    } else {
        let ws = WorkspaceView {
            id: WS_ID.into(),
            name: req.name,
            env_id: req.env_id,
            namespace: "adb-sbu-fi".into(),
            owner_id: "user-0001".into(),
            owner_upn: "alice@contoso.com".into(),
            pinned_digest: "sha256:0000".into(),
            catalog_digest: "sha256:0000".into(),
            image_drift: false,
            generation: 1,
            desired_state: WorkspaceDesiredState::Running,
            status: WorkspaceRuntimeStatus::Pending,
            host_alias: format!("adb-{WS_ID}"),
            host_public_key: state.host_pub.clone(),
            ssh_principal: format!("ws-{WS_ID}-g1"),
            repo_url: req.repo_url,
            started_at: Some(now),
            stop_at: Some(now + Duration::minutes(120)),
            hard_end: Some(now + Duration::minutes(480)),
            created_at: now,
            app_id: None,
            held_until: None,
        };
        map.insert(WS_ID.into(), ws.clone());
        (ws, true)
    };
    Json(Envelope::ok(WorkspaceUpResponse {
        workspace: ws,
        created,
    }))
}

async fn ws_list(State(state): State<Arc<MockState>>) -> Json<Envelope<WorkspaceListResponse>> {
    let map = state.workspaces.lock().await;
    let workspaces: Vec<_> = map.values().cloned().collect();
    let running = workspaces
        .iter()
        .filter(|w| w.status == WorkspaceRuntimeStatus::Running)
        .count() as u32;
    let total = workspaces.len() as u32;
    Json(Envelope::ok(WorkspaceListResponse {
        workspaces,
        quota: QuotaSummary {
            running_workspaces: running,
            max_running_workspaces: 2,
            total_workspaces: total,
            max_total_workspaces: 5,
        },
    }))
}

async fn ws_show(
    State(state): State<Arc<MockState>>,
    AxumPath(id_or_name): AxumPath<String>,
) -> Response {
    let mut map = state.workspaces.lock().await;
    let key = map
        .iter()
        .find(|(k, v)| *k == &id_or_name || v.name == id_or_name)
        .map(|(k, _)| k.clone());
    let Some(k) = key else {
        return (
            StatusCode::NOT_FOUND,
            Json(Envelope::<WorkspaceView>::err(
                ErrorCode::NotFound,
                "workspace not found",
            )),
        )
            .into_response();
    };
    let ws = map.get_mut(&k).unwrap();
    if ws.status == WorkspaceRuntimeStatus::Pending {
        let count = state.poll_count.fetch_add(1, Ordering::SeqCst);
        if count >= 1 {
            ws.status = WorkspaceRuntimeStatus::Running;
        }
    }
    Json(Envelope::ok(ws.clone())).into_response()
}

async fn ws_stop(
    State(state): State<Arc<MockState>>,
    AxumPath(id_or_name): AxumPath<String>,
) -> Response {
    let mut map = state.workspaces.lock().await;
    let key = map
        .iter()
        .find(|(k, v)| *k == &id_or_name || v.name == id_or_name)
        .map(|(k, _)| k.clone());
    let Some(k) = key else {
        return (
            StatusCode::NOT_FOUND,
            Json(Envelope::<WorkspaceView>::err(
                ErrorCode::NotFound,
                "not found",
            )),
        )
            .into_response();
    };
    let ws = map.get_mut(&k).unwrap();
    ws.desired_state = WorkspaceDesiredState::Stopped;
    ws.status = WorkspaceRuntimeStatus::Stopped;
    Json(Envelope::ok(ws.clone())).into_response()
}

async fn ssh_cert(
    State(state): State<Arc<MockState>>,
    AxumPath(_id): AxumPath<String>,
    Json(req): Json<SshCertRequest>,
) -> Json<Envelope<SshCertResponse>> {
    state.cert_calls.fetch_add(1, Ordering::SeqCst);
    let user_pub = PublicKey::from_openssh(&req.public_key).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut builder =
        CertBuilder::new_with_random_nonce(&mut rand::rngs::OsRng, user_pub, now - 5, now + 300)
            .unwrap();
    builder.valid_principal(format!("ws-{WS_ID}-g1")).unwrap();
    builder.key_id("mock-cert").unwrap();
    let cert = builder.sign(&state.ca_key).unwrap();
    Json(Envelope::ok(SshCertResponse {
        certificate: cert.to_openssh().unwrap(),
        principal: format!("ws-{WS_ID}-g1"),
        host_alias: format!("adb-{WS_ID}"),
        host_public_key: state.host_pub.clone(),
        workspace_id: WS_ID.into(),
        generation: 1,
        expires_at: Utc::now() + Duration::seconds(300),
    }))
}

async fn tunnel_ticket(
    State(state): State<Arc<MockState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let map = state.workspaces.lock().await;
    let Some(ws) = map.get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(Envelope::<TunnelTicketResponse>::err(
                ErrorCode::NotFound,
                "workspace not found",
            )),
        )
            .into_response();
    };
    if ws.status != WorkspaceRuntimeStatus::Running {
        return (
            StatusCode::CONFLICT,
            Json(Envelope::<TunnelTicketResponse>::err_full(
                agent_devbox_protocol::ErrorBody {
                    code: ErrorCode::WorkspaceStopped,
                    message: format!("workspace `{}` is stopped", ws.name),
                    hint: Some(format!("Run: agent-devbox open {}", ws.name)),
                    details: Some(serde_json::json!({ "name": ws.name })),
                },
            )),
        )
            .into_response();
    }
    Json(Envelope::ok(TunnelTicketResponse {
        ticket: "ticket-xyz-123".into(),
        tunnel_ws_url: state.base_ws_url.clone(),
        workspace_id: ws.id.clone(),
        generation: ws.generation,
        expires_at: Utc::now() + Duration::seconds(60),
    }))
    .into_response()
}

async fn tunnel_ws(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if headers.contains_key(axum::http::header::ORIGIN) {
        state.ws_saw_origin.store(true, Ordering::SeqCst);
    }
    if !query.contains_key("ticket")
        && headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            == Some("Bearer ticket-xyz-123")
    {
        state.ws_ticket_ok.store(true, Ordering::SeqCst);
    } else {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(handle_echo_ws)
}

async fn handle_echo_ws(mut socket: WebSocket) {
    while let Some(Ok(msg)) = socket.recv().await {
        match msg {
            AxumWsMsg::Binary(bytes) => {
                // Prefix echoed bytes so test verifies real server round-trip.
                let mut reply = b"ECHO:".to_vec();
                reply.extend_from_slice(&bytes);
                if socket.send(AxumWsMsg::Binary(reply.into())).await.is_err() {
                    break;
                }
            }
            AxumWsMsg::Close(_) => {
                let _ = socket.send(AxumWsMsg::Close(None)).await;
                break;
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn e2e_env_ws_open_cert_and_ws_proxy_relay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let state = Arc::new(MockState::new(addr));

    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/api/v1/whoami", get(whoami))
        .route("/api/v1/envs", get(env_list))
        .route("/api/v1/envs/{sbu}/{name}/check", get(env_check))
        .route("/api/v1/workspaces", get(ws_list).post(ws_up))
        .route("/api/v1/workspaces/{id}", get(ws_show))
        .route("/api/v1/workspaces/{id}/stop", post(ws_stop))
        .route("/api/v1/workspaces/{id}/ssh-cert", post(ssh_cert))
        .route("/api/v1/workspaces/{id}/tunnel-ticket", post(tunnel_ticket))
        .route("/api/v1/tunnel/ws", get(tunnel_ws))
        .with_state(state.clone());

    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = TempDir::new().unwrap();

    // 1. env list
    let out = tokio::task::spawn_blocking({
        let d = dir.path().to_path_buf();
        let u = base_url.clone();
        move || {
            Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
                .env("AGENT_DEVBOX_STATE_DIR", d)
                .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
                .env("NO_PROXY", "127.0.0.1,localhost")
                .args(["--json", "--url", &u, "env", "list"])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["envs"].as_array().unwrap().len(), 2);

    // 2. env check allowed -> exit 0
    let dir_path = dir.path().to_path_buf();
    let u = base_url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_STATE_DIR", dir_path)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--json", "--url", &u, "env", "check", "fi/python-data"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["data"]["allowed"], true);

    // 3. env check denied -> exit 3 AND structured JSON with missing_groups + request_url
    let dir_path = dir.path().to_path_buf();
    let u = base_url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_STATE_DIR", dir_path)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--json", "--url", &u, "env", "check", "risk/restricted"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(ExitCode::SetupOrAccess.as_i32()));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["allowed"], false);
    assert_eq!(v["data"]["missing_groups"][0]["name"], "sg-risk-dev");
    assert_eq!(
        v["data"]["request_url"],
        "https://access.contoso.internal/request/sg-risk-dev"
    );

    // 4. ws up (polls Pending -> Running)
    let dir_path = dir.path().to_path_buf();
    let u = base_url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_STATE_DIR", dir_path)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args([
                "--json",
                "--url",
                &u,
                "--timeout",
                "10",
                "ws",
                "up",
                "--env",
                "fi/python-data",
                "--name",
                WS_NAME,
            ])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "ws up stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["data"]["workspace"]["status"], "running");

    // 5. open --no-launch writes keypair, cert, known_hosts, ssh/config
    let dir_path = dir.path().to_path_buf();
    let u = base_url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_USER_SSH_CONFIG", dir_path.join(".ssh/config"))
            .env("AGENT_DEVBOX_STATE_DIR", dir_path)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--json", "--url", &u, "open", WS_NAME, "--no-launch"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "open stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let open_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let cfg_path = open_json["data"]["ssh_config_path"].as_str().unwrap();
    let cfg_text = std::fs::read_to_string(cfg_path).unwrap();
    assert!(cfg_text.contains(&format!("Match host adb-{WS_ID} exec")));
    assert!(cfg_text.contains("StrictHostKeyChecking yes"));
    // SSH runs both hidden commands against the server that `open` was given.
    assert!(cfg_text.contains(&format!("--url {base_url} ssh-cert adb-{WS_ID}")));
    assert!(cfg_text.contains(&format!("--url {base_url} ssh-proxy adb-{WS_ID}")));
    assert_eq!(state.cert_calls.load(Ordering::SeqCst), 1);

    // 6. ssh-cert skips refresh when cached cert has >60s remaining (silent exit 0)
    let dir_path = dir.path().to_path_buf();
    let u = base_url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_STATE_DIR", dir_path)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--url", &u, "ssh-cert", &format!("adb-{WS_ID}")])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty(), "ssh-cert must be silent on success");
    assert_eq!(
        state.cert_calls.load(Ordering::SeqCst),
        1,
        "fresh cert should skip refresh"
    );

    // 6b. Corrupt/expire cached cert -> ssh-cert refreshes atomically and stays silent.
    let expired_cert_path =
        agent_devbox_cli::config::ssh_cert_path(dir.path(), &format!("adb-{WS_ID}"));
    std::fs::write(&expired_cert_path, "expired-invalid-cert\n").unwrap();
    let dir_path = dir.path().to_path_buf();
    let u = base_url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_STATE_DIR", dir_path)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--url", &u, "ssh-cert", &format!("adb-{WS_ID}")])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert_eq!(
        state.cert_calls.load(Ordering::SeqCst),
        2,
        "stale/invalid cert should trigger refresh"
    );
    assert!(std::fs::read_to_string(&expired_cert_path)
        .unwrap()
        .starts_with("ssh-ed25519-cert-v01@openssh.com "));

    // 7. ssh-proxy subprocess bidirectional WebSocket relay (no Origin header, raw bytes only on stdout)
    let dir_path = dir.path().to_path_buf();
    let u = base_url.clone();
    let proxy_out = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut child = Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_STATE_DIR", dir_path)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--url", &u, "ssh-proxy", &format!("adb-{WS_ID}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        stdin.write_all(b"SSH-2.0-OpenSSH_test\r\n").unwrap();
        stdin.flush().unwrap();
        let expected = b"ECHO:SSH-2.0-OpenSSH_test\r\n";
        let mut buf = vec![0u8; expected.len()];
        stdout.read_exact(&mut buf).unwrap();
        drop(stdin);
        let status = child.wait().unwrap();
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        (status, buf, stderr)
    })
    .await
    .unwrap();

    assert!(
        state.ws_ticket_ok.load(Ordering::SeqCst),
        "ssh-proxy failed to pass valid ticket: stderr={}",
        proxy_out.2
    );
    assert!(
        !state.ws_saw_origin.load(Ordering::SeqCst),
        "ssh-proxy MUST NOT send an Origin header"
    );
    assert_eq!(
        proxy_out.0.code(),
        Some(0),
        "ssh-proxy stderr: {}",
        proxy_out.2
    );
    assert_eq!(proxy_out.1, b"ECHO:SSH-2.0-OpenSSH_test\r\n");

    // 8. Also verify deterministic bidirectional relay via library helper & HTTP CONNECT proxy.
    let (ws_url, req) =
        agent_devbox_cli::proxy::build_tunnel_ws_request(&state.base_ws_url, "ticket-xyz-123")
            .unwrap();
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let saw_connect_auth = Arc::new(AtomicBool::new(false));
    let saw_connect_auth_srv = saw_connect_auth.clone();
    let target_addr = addr;
    let proxy_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut inbound, _) = proxy_listener.accept().await.unwrap();
        let mut req_bytes = Vec::new();
        let mut b = [0u8; 1];
        while !req_bytes.ends_with(b"\r\n\r\n") {
            let n = inbound.read(&mut b).await.unwrap();
            if n == 0 {
                return;
            }
            req_bytes.push(b[0]);
        }
        let req_text = String::from_utf8_lossy(&req_bytes);
        assert!(req_text.starts_with(&format!("CONNECT {target_addr} HTTP/1.1")));
        // The URL's `p%40ss` is the password `p@ss`.
        if req_text.contains("Proxy-Authorization: Basic dXNlcjpwQHNz\r\n") {
            saw_connect_auth_srv.store(true, Ordering::SeqCst);
        }
        let mut upstream = tokio::net::TcpStream::connect(target_addr).await.unwrap();
        inbound
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut upstream).await;
    });

    let proxy_url_str = format!("http://user:p%40ss@{proxy_addr}");
    let ws_stream = agent_devbox_cli::proxy::connect_ws(
        &ws_url,
        req,
        Some(&proxy_url_str),
        std::time::Duration::from_secs(5),
    )
    .await
    .unwrap();
    let (mut c_reader, c_writer) = tokio::io::duplex(1024);
    let (s_reader, mut s_writer) = tokio::io::duplex(1024);
    let relay_task = tokio::spawn(async move {
        agent_devbox_cli::proxy::relay_streams_ws(s_reader, c_writer, ws_stream).await
    });
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    s_writer.write_all(b"HELLO-PROXY").await.unwrap();
    s_writer.flush().await.unwrap();
    let mut got = vec![0u8; b"ECHO:HELLO-PROXY".len()];
    c_reader.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"ECHO:HELLO-PROXY");
    assert!(saw_connect_auth.load(Ordering::SeqCst));
    drop(s_writer);
    let _ = relay_task.await.unwrap();
    proxy_task.abort();

    // 9. Stop workspace, then confirm ssh-proxy fails fast with actionable hint and empty stdout.
    let dir_path = dir.path().to_path_buf();
    let u = base_url.clone();
    let stop_out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_STATE_DIR", dir_path)
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(["--json", "--url", &u, "ws", "stop", WS_NAME])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(stop_out.status.code(), Some(0));

    let stopped_proxy = tokio::task::spawn_blocking({
        let dir_path = dir.path().to_path_buf();
        let u = base_url.clone();
        move || {
            Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
                .env("AGENT_DEVBOX_STATE_DIR", dir_path)
                .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
                .env("NO_PROXY", "127.0.0.1,localhost")
                .args([
                    "--url",
                    &u,
                    "--timeout",
                    "10",
                    "ssh-proxy",
                    &format!("adb-{WS_ID}"),
                ])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert_eq!(
        stopped_proxy.status.code(),
        Some(ExitCode::SetupOrAccess.as_i32())
    );
    assert!(
        stopped_proxy.stdout.is_empty(),
        "ssh-proxy must never print errors to stdout"
    );
    let stderr_text = String::from_utf8_lossy(&stopped_proxy.stderr);
    assert!(
        stderr_text.contains(&format!("Run: agent-devbox open {WS_NAME}")),
        "unexpected stderr: {stderr_text}"
    );

    server_handle.abort();
}
