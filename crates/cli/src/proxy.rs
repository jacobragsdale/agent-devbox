use std::time::Duration;

use agent_devbox_protocol::ErrorCode;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use http::header::{HeaderValue, AUTHORIZATION, ORIGIN};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async_tls_with_config, Connector, MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::client::ApiClient;
use crate::config::{parse_host_alias, ProxyEnv};
use crate::error::{CliError, CliResult};

const RELAY_BUF_BYTES: usize = 16 * 1024;
const WS_PING_INTERVAL: Duration = Duration::from_secs(30);

/// Put the single-use ticket in a sensitive header, outside proxy request URLs.
pub fn build_tunnel_ws_request(
    tunnel_ws_url: &str,
    ticket: &str,
) -> CliResult<(Url, http::Request<()>)> {
    let url = Url::parse(tunnel_ws_url).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("invalid tunnel WebSocket URL: {e}"),
        )
    })?;
    match url.scheme() {
        "ws" | "wss" => {}
        other => {
            return Err(CliError::new(
                ErrorCode::Internal,
                format!("unsupported tunnel WebSocket scheme `{other}`"),
            ));
        }
    }
    if url.query_pairs().any(|(key, _)| key == "ticket")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(CliError::new(
            ErrorCode::InvalidInput,
            "tunnel URL must not contain credentials",
        ));
    }
    let mut auth = HeaderValue::from_str(&format!("Bearer {ticket}"))
        .map_err(|_| CliError::new(ErrorCode::Internal, "invalid tunnel ticket"))?;
    auth.set_sensitive(true);

    let mut req = url.as_str().into_client_request().map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to construct WebSocket upgrade request: {e}"),
        )
    })?;
    // Strictly never send a browser Origin header on CLI tunnel connections.
    req.headers_mut().insert(AUTHORIZATION, auth);
    req.headers_mut().remove(ORIGIN);
    Ok((url, req))
}

/// Runs the internal `ssh-proxy <host_alias>` relay:
/// - Never wakes a stopped workspace (fails fast with `Run: agent-devbox open <name>`).
/// - Obtains a single-use tunnel ticket from `api`.
/// - Opens an HTTP/1.1 WebSocket (supporting `HTTPS_PROXY`/`HTTP_PROXY` CONNECT tunnel).
/// - Relays raw SSH bytes between stdin/stdout and WebSocket binary frames.
/// - NEVER writes anything except raw SSH bytes to stdout.
pub async fn run_ssh_proxy(client: &ApiClient, host_alias: &str) -> CliResult<()> {
    let ws_id = parse_host_alias(host_alias)?;
    // Set by the app session's SSH child; app workspaces refuse a ticket without it.
    let editor_session = crate::client::editor_session_from_env()?;

    let ticket_resp = client
        .request_tunnel_ticket(ws_id, editor_session.as_deref())
        .await
        .map_err(|err| {
            if err.code == ErrorCode::WorkspaceStopped {
                let name = err
                    .details
                    .as_ref()
                    .and_then(|d| d.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(ws_id);
                let hint = err
                    .hint
                    .unwrap_or_else(|| format!("Run: agent-devbox open {name}"));
                CliError {
                    code: err.code,
                    message: err.message,
                    hint: Some(hint),
                    details: err.details,
                }
            } else {
                err
            }
        })?;

    let (ws_url, req) = build_tunnel_ws_request(&ticket_resp.tunnel_ws_url, &ticket_resp.ticket)?;
    let proxy_env = ProxyEnv::from_env();
    let proxy_url = proxy_env.proxy_for(&ws_url);

    let ws_stream = connect_ws(&ws_url, req, proxy_url, client.timeout()).await?;
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    relay_streams_ws(stdin, stdout, ws_stream).await
}

/// Connects to the WebSocket relay, optionally traversing an HTTP CONNECT proxy.
pub async fn connect_ws(
    ws_url: &Url,
    req: http::Request<()>,
    proxy_url: Option<&str>,
    timeout: Duration,
) -> CliResult<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    if let Some(proxy_raw) = proxy_url {
        let proxy_stream =
            tokio::time::timeout(timeout, open_http_connect_tunnel(proxy_raw, ws_url))
                .await
                .map_err(|_| {
                    CliError::new(ErrorCode::Timeout, "proxy CONNECT tunnel timed out")
                })??;
        let connector = if ws_url.scheme() == "wss" {
            None
        } else {
            Some(Connector::Plain)
        };
        let (ws, _resp) = tokio::time::timeout(
            timeout,
            client_async_tls_with_config(req, proxy_stream, None, connector),
        )
        .await
        .map_err(|_| {
            CliError::new(
                ErrorCode::Timeout,
                "WebSocket handshake over proxy timed out",
            )
        })?
        .map_err(|e| {
            CliError::new(
                ErrorCode::RuntimeError,
                format!("WebSocket connection over proxy failed: {e}"),
            )
        })?;
        Ok(ws)
    } else {
        let (ws, _resp) = tokio::time::timeout(timeout, tokio_tungstenite::connect_async(req))
            .await
            .map_err(|_| CliError::new(ErrorCode::Timeout, "WebSocket connect timed out"))?
            .map_err(|e| {
                CliError::new(
                    ErrorCode::RuntimeError,
                    format!("WebSocket tunnel connection failed: {e}"),
                )
            })?;
        Ok(ws)
    }
}

/// Opens an HTTP/1.1 `CONNECT host:port` tunnel through `proxy_raw`.
pub async fn open_http_connect_tunnel(proxy_raw: &str, target: &Url) -> CliResult<TcpStream> {
    let proxy = Url::parse(proxy_raw)
        .map_err(|e| CliError::new(ErrorCode::InvalidInput, format!("invalid proxy URL: {e}")))?;
    let proxy_host = proxy
        .host_str()
        .ok_or_else(|| CliError::new(ErrorCode::InvalidInput, "proxy URL is missing a host"))?;
    let proxy_port = proxy.port_or_known_default().unwrap_or(8080);

    let target_host = target.host_str().ok_or_else(|| {
        CliError::new(ErrorCode::InvalidInput, "target WebSocket URL missing host")
    })?;
    let target_port = target
        .port_or_known_default()
        .unwrap_or(if target.scheme() == "wss" { 443 } else { 80 });
    let authority = format_authority(target_host, target_port);

    let mut stream = TcpStream::connect((proxy_host, proxy_port))
        .await
        .map_err(|e| {
            CliError::new(
                ErrorCode::RuntimeError,
                format!("failed to connect to proxy `{proxy_host}:{proxy_port}`: {e}"),
            )
        })?;

    let mut req_buf = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if !proxy.username().is_empty() || proxy.password().is_some() {
        let user = proxy.username();
        let pass = proxy.password().unwrap_or("");
        let encoded = BASE64.encode(format!("{user}:{pass}").as_bytes());
        req_buf.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    req_buf.push_str("\r\n");

    stream.write_all(req_buf.as_bytes()).await.map_err(|e| {
        CliError::new(
            ErrorCode::RuntimeError,
            format!("failed to send HTTP CONNECT to proxy: {e}"),
        )
    })?;
    stream.flush().await.map_err(|e| {
        CliError::new(
            ErrorCode::RuntimeError,
            format!("failed to flush HTTP CONNECT to proxy: {e}"),
        )
    })?;

    // Read response headers until `\r\n\r\n` (bounded to 16 KiB).
    let mut header_bytes = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        if header_bytes.len() >= 16 * 1024 {
            return Err(CliError::new(
                ErrorCode::RuntimeError,
                "proxy HTTP CONNECT response headers exceeded 16 KiB",
            ));
        }
        let n = stream.read(&mut byte).await.map_err(|e| {
            CliError::new(
                ErrorCode::RuntimeError,
                format!("failed reading proxy CONNECT response: {e}"),
            )
        })?;
        if n == 0 {
            return Err(CliError::new(
                ErrorCode::RuntimeError,
                "proxy closed connection during HTTP CONNECT handshake",
            ));
        }
        header_bytes.push(byte[0]);
    }

    let status_line = String::from_utf8_lossy(&header_bytes)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&code) {
        return Err(CliError::new(
            ErrorCode::RuntimeError,
            format!("proxy HTTP CONNECT rejected target `{authority}`: {status_line}"),
        ));
    }

    Ok(stream)
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Relays raw bytes bidirectionally between `reader`/`writer` and a WebSocket stream.
pub async fn relay_streams_ws<R, W>(
    mut reader: R,
    mut writer: W,
    ws_stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
) -> CliResult<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let mut buf = vec![0u8; RELAY_BUF_BYTES];
    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    ping_interval.tick().await; // skip immediate tick

    let mut stdin_open = true;

    loop {
        tokio::select! {
            read_res = reader.read(&mut buf), if stdin_open => {
                match read_res {
                    Ok(0) => {
                        stdin_open = false;
                        let _ = ws_tx.send(Message::Close(None)).await;
                        let _ = ws_tx.flush().await;
                    }
                    Ok(n) => {
                        ws_tx
                            .send(Message::Binary(buf[..n].to_vec().into()))
                            .await
                            .map_err(|e| CliError::new(ErrorCode::RuntimeError, format!("tunnel send failed: {e}")))?;
                    }
                    Err(e) => {
                        return Err(CliError::new(ErrorCode::RuntimeError, format!("stdin read failed: {e}")));
                    }
                }
            }
            _ = ping_interval.tick() => {
                if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            ws_msg = ws_rx.next() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data))) => {
                        writer.write_all(&data).await.map_err(|e| {
                            CliError::new(ErrorCode::RuntimeError, format!("stdout write failed: {e}"))
                        })?;
                        writer.flush().await.map_err(|e| {
                            CliError::new(ErrorCode::RuntimeError, format!("stdout flush failed: {e}"))
                        })?;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = ws_tx.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        break;
                    }
                    Some(Ok(Message::Text(_))) => {
                        // Control-plane tunnel carries binary SSH frames only; ignore stray text frames.
                    }
                    Some(Ok(Message::Frame(_))) => {}
                    Some(Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed))
                    | Some(Err(tokio_tungstenite::tungstenite::Error::AlreadyClosed)) => {
                        break;
                    }
                    Some(Err(tokio_tungstenite::tungstenite::Error::Protocol(
                        tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                    ))) if !stdin_open => {
                        // Some relays/servers close TCP right after receiving our Close frame.
                        break;
                    }
                    Some(Err(e)) => {
                        return Err(CliError::new(ErrorCode::RuntimeError, format!("tunnel receive failed: {e}")));
                    }
                }
            }
        }
    }

    let _ = writer.flush().await;
    Ok(())
}
