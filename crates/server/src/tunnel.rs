use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent_devbox_protocol::{routes, Envelope, TunnelHeartbeatResponse, TunnelRevokeRequest};
use async_trait::async_trait;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};

use crate::auth::{extract_bearer_token, verify_internal_secret, verify_tunnel_ticket};
use crate::error::{ok_json, ApiError, ApiResult};

pub const WS_KEEPALIVE_INTERVAL_SECS: u64 = 25;
const TCP_BUF_SIZE: usize = 32 * 1024;
const TCP_CONNECT_TIMEOUT_SECS: u64 = 10;

/// `TunnelHeartbeatRequest` plus the check made before a new connection is relayed. Local
/// to the server crate: the protocol type has no field for it, and a relay of an older
/// build leaves both out.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelayHeartbeat {
    pub workspace_id: String,
    pub generation: u64,
    /// Set on the check before a connection; periodic heartbeats leave it false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub connecting: bool,
    /// The writer session the ticket names, on the check before a connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_session: Option<String>,
}

/// Optional in-process heartbeat handler used in `--role all` mode.
#[async_trait]
pub trait HeartbeatSink: Send + Sync {
    async fn heartbeat(&self, req: RelayHeartbeat) -> anyhow::Result<TunnelHeartbeatResponse>;
}

type ActiveSessionEntry = (u64, Arc<Notify>);
type ActiveSessionMap = HashMap<String, Vec<ActiveSessionEntry>>;

#[derive(Clone)]
pub struct TunnelState {
    pub jwt_secret: String,
    pub internal_secret: String,
    pub api_internal_url: String,
    pub heartbeat_interval: Duration,
    consumed_jtis: Arc<Mutex<HashMap<String, i64>>>,
    active_sessions: Arc<Mutex<ActiveSessionMap>>,
    next_session_id: Arc<AtomicU64>,
    http_client: reqwest::Client,
    in_process_heartbeat: Option<Arc<dyn HeartbeatSink>>,
}

impl TunnelState {
    pub fn new(
        jwt_secret: String,
        internal_secret: String,
        api_internal_url: String,
        heartbeat_interval: Duration,
    ) -> Self {
        Self {
            jwt_secret,
            internal_secret,
            api_internal_url: api_internal_url.trim_end_matches('/').to_string(),
            heartbeat_interval,
            consumed_jtis: Arc::new(Mutex::new(HashMap::new())),
            active_sessions: Arc::new(Mutex::new(HashMap::new())),
            next_session_id: Arc::new(AtomicU64::new(1)),
            http_client: reqwest::Client::new(),
            in_process_heartbeat: None,
        }
    }

    pub fn with_in_process_heartbeat(mut self, sink: Arc<dyn HeartbeatSink>) -> Self {
        self.in_process_heartbeat = Some(sink);
        self
    }

    /// Atomically checks whether `jti` has already been used; if not, records it
    /// until `exp` (pruning expired entries).
    pub async fn consume_jti(&self, jti: &str, exp: i64) -> bool {
        let now = Utc::now().timestamp();
        let mut map = self.consumed_jtis.lock().await;
        map.retain(|_, &mut e| e >= now - 10);
        if map.contains_key(jti) {
            return false;
        }
        map.insert(jti.to_string(), exp);
        true
    }

    /// Immediately notifies and severs all active WebSocket tunnels for `workspace_id`.
    pub async fn revoke_workspace(&self, workspace_id: &str, reason: &str) -> usize {
        let sessions = {
            let map = self.active_sessions.lock().await;
            map.get(workspace_id).cloned().unwrap_or_default()
        };
        let count = sessions.len();
        if count > 0 {
            tracing::info!(
                workspace_id = %workspace_id,
                sessions = count,
                reason = %reason,
                "revoking active SSH tunnel sessions"
            );
        }
        for (_, notify) in sessions {
            notify.notify_one();
        }
        count
    }

    pub async fn active_session_count(&self, workspace_id: &str) -> usize {
        self.active_sessions
            .lock()
            .await
            .get(workspace_id)
            .map_or(0, Vec::len)
    }

    async fn register_session(&self, workspace_id: &str) -> (u64, Arc<Notify>) {
        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let notify = Arc::new(Notify::new());
        let mut map = self.active_sessions.lock().await;
        map.entry(workspace_id.to_string())
            .or_default()
            .push((id, notify.clone()));
        (id, notify)
    }

    async fn unregister_session(&self, workspace_id: &str, session_id: u64) {
        let mut map = self.active_sessions.lock().await;
        if let Some(list) = map.get_mut(workspace_id) {
            list.retain(|(id, _)| *id != session_id);
            if list.is_empty() {
                map.remove(workspace_id);
            }
        }
    }

    async fn send_heartbeat(
        &self,
        workspace_id: &str,
        generation: u64,
        connecting: bool,
        editor_session: Option<String>,
    ) -> anyhow::Result<TunnelHeartbeatResponse> {
        let req = RelayHeartbeat {
            workspace_id: workspace_id.to_string(),
            generation,
            connecting,
            editor_session,
        };
        if let Some(sink) = &self.in_process_heartbeat {
            return sink.heartbeat(req).await;
        }
        let url = format!("{}{}", self.api_internal_url, routes::INTERNAL_HEARTBEAT);
        let resp = self
            .http_client
            .post(&url)
            .header("x-internal-secret", &self.internal_secret)
            .json(&req)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("heartbeat API returned HTTP {}", resp.status());
        }
        let env: Envelope<TunnelHeartbeatResponse> = resp.json().await?;
        match env {
            Envelope::Ok { data, .. } => Ok(data),
            Envelope::Err { error, .. } => {
                anyhow::bail!("heartbeat API error: {}", error.message)
            }
        }
    }
}

pub fn tunnel_router(state: TunnelState) -> Router {
    Router::new()
        .route(routes::HEALTHZ, get(tunnel_healthz))
        .route(routes::TUNNEL_WS, get(tunnel_ws_handler))
        .route(routes::INTERNAL_REVOKE, post(internal_revoke_handler))
        .layer(axum::middleware::from_fn(reject_origin))
        .with_state(state)
}

/// Mountable tunnel routes without `/healthz` (used when `--role all` combines API + tunnel).
pub fn tunnel_sub_router(state: TunnelState) -> Router {
    Router::new()
        .route(routes::TUNNEL_WS, get(tunnel_ws_handler))
        .route(routes::INTERNAL_REVOKE, post(internal_revoke_handler))
        .layer(axum::middleware::from_fn(reject_origin))
        .with_state(state)
}

async fn reject_origin(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if req.headers().contains_key(header::ORIGIN) {
        return ApiError::access_denied("browser Origin forbidden").into_response();
    }
    next.run(req).await
}
async fn tunnel_healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(Envelope::ok(json!({ "status": "ok", "role": "tunnel" }))),
    )
}

#[derive(Debug, Deserialize)]
struct TunnelQuery {
    ticket: Option<String>,
}

async fn tunnel_ws_handler(
    State(state): State<TunnelState>,
    headers: HeaderMap,
    Query(query): Query<TunnelQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    // Defense-in-depth: strictly reject any browser-initiated WebSocket upgrade.
    if headers.contains_key(header::ORIGIN) {
        return ApiError::access_denied("Origin header is forbidden on tunnel WebSocket")
            .into_response();
    }

    // Allow older CLI builds during a relay-first rollout. Never fall back from
    // an invalid Authorization header or accept two sources of credentials.
    let ticket = match (
        headers.get_all(header::AUTHORIZATION).iter().count(),
        query.ticket.as_deref(),
    ) {
        (1, None) => extract_bearer_token(&headers),
        (0, legacy) => legacy.filter(|s| !s.trim().is_empty()),
        _ => return ApiError::unauthorized("ambiguous tunnel ticket").into_response(),
    };
    let Some(ticket) = ticket else {
        return ApiError::unauthorized("missing tunnel ticket").into_response();
    };

    let claims = match verify_tunnel_ticket(&state.jwt_secret, ticket) {
        Ok(c) => c,
        Err(err) => return err.into_response(),
    };

    let pod_addr: SocketAddr = match claims.pod_addr.parse() {
        Ok(addr) => addr,
        Err(_) => {
            return ApiError::invalid_input("ticket pod_addr is not a valid socket address")
                .into_response();
        }
    };

    if !state.consume_jti(&claims.jti, claims.exp).await {
        return ApiError::unauthorized("tunnel ticket has already been used").into_response();
    }

    let ws_id = claims.ws_id;
    let generation = claims.generation;
    let editor_session = claims.editor_session;
    ws.on_upgrade(move |socket| {
        relay_session(state, socket, ws_id, generation, editor_session, pod_addr)
    })
}

async fn relay_session(
    state: TunnelState,
    socket: WebSocket,
    workspace_id: String,
    generation: u64,
    editor_session: Option<String>,
    pod_addr: SocketAddr,
) {
    let (session_id, cancel_notify) = state.register_session(&workspace_id).await;

    // Reject unused tickets issued before a stop, a generation change or a writer session
    // take-over.
    let check = state
        .send_heartbeat(&workspace_id, generation, true, editor_session)
        .await;
    if !matches!(check, Ok(reply) if reply.active) {
        state.unregister_session(&workspace_id, session_id).await;
        return;
    }
    let stream = match tokio::time::timeout(
        Duration::from_secs(TCP_CONNECT_TIMEOUT_SECS),
        TcpStream::connect(pod_addr),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            tracing::warn!(workspace_id = %workspace_id, %pod_addr, error = %err, "failed to connect to pod SSH");
            let mut socket = socket;
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: 1011,
                    reason: "pod unreachable".into(),
                })))
                .await;
            state.unregister_session(&workspace_id, session_id).await;
            return;
        }
        Err(_) => {
            tracing::warn!(workspace_id = %workspace_id, %pod_addr, "timed out connecting to pod SSH");
            let mut socket = socket;
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: 1011,
                    reason: "pod connect timeout".into(),
                })))
                .await;
            state.unregister_session(&workspace_id, session_id).await;
            return;
        }
    };

    let _ = stream.set_nodelay(true);
    let (mut tcp_read, mut tcp_write) = stream.into_split();
    let (mut ws_tx, mut ws_rx) = socket.split();

    let mut ping_interval = tokio::time::interval(Duration::from_secs(WS_KEEPALIVE_INTERVAL_SECS));
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume immediate first tick
    ping_interval.tick().await;

    let mut hb_interval = tokio::time::interval(state.heartbeat_interval);
    hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    hb_interval.tick().await;

    let mut buf = vec![0u8; TCP_BUF_SIZE];
    let mut close_reason: Option<&'static str> = None;

    loop {
        tokio::select! {
            _ = cancel_notify.notified() => {
                close_reason = Some("workspace revoked or stopped");
                break;
            }
            _ = ping_interval.tick() => {
                if ws_tx.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
            _ = hb_interval.tick() => {
                match state.send_heartbeat(&workspace_id, generation, false, None).await {
                    Ok(resp) if !resp.active => {
                        tracing::info!(workspace_id = %workspace_id, "heartbeat reports workspace inactive; closing tunnel");
                        close_reason = Some("lease expired or workspace stopped");
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(workspace_id = %workspace_id, error = %err, "tunnel heartbeat failed");
                    }
                }
            }
            read_res = tcp_read.read(&mut buf) => {
                match read_res {
                    Ok(0) => break,
                    Ok(n) => {
                        let data = Bytes::copy_from_slice(&buf[..n]);
                        if ws_tx.send(Message::Binary(data)).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::debug!(workspace_id = %workspace_id, error = %err, "pod TCP read error");
                        break;
                    }
                }
            }
            ws_msg = ws_rx.next() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data))) => {
                        if tcp_write.write_all(&data).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if tcp_write.write_all(text.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(payload))) => {
                        if ws_tx.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Err(err)) => {
                        tracing::debug!(workspace_id = %workspace_id, error = %err, "WS read error");
                        break;
                    }
                }
            }
        }
    }

    if let Some(reason) = close_reason {
        let _ = ws_tx
            .send(Message::Close(Some(CloseFrame {
                code: 1008,
                reason: reason.into(),
            })))
            .await;
    } else {
        let _ = ws_tx.send(Message::Close(None)).await;
    }
    let _ = tcp_write.shutdown().await;
    state.unregister_session(&workspace_id, session_id).await;
}

async fn internal_revoke_handler(
    State(state): State<TunnelState>,
    headers: HeaderMap,
    Json(req): Json<TunnelRevokeRequest>,
) -> ApiResult<serde_json::Value> {
    verify_internal_secret(&headers, &state.internal_secret)?;
    let closed = state.revoke_workspace(&req.workspace_id, &req.reason).await;
    ok_json(json!({
        "workspace_id": req.workspace_id,
        "revoked_sessions": closed
    }))
}
