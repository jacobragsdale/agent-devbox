use agent_devbox_protocol::WorkspaceDesiredState;
use axum::body::{to_bytes, Body};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use std::collections::HashMap;

use crate::api_routes::ApiState;
use crate::auth::{extract_bearer_token, verify_pod_token};
use crate::error::ApiError;

const MAX_RECEIVE_PACK_BODY_BYTES: usize = 64 * 1024 * 1024;
const FORBIDDEN_REF: &str = "refs/heads/main";

/// Extracts pod workspace token from either `Authorization: Bearer <tok>` or
/// HTTP Basic auth password (since `git` smart-HTTP clients send Basic auth).
fn extract_pod_token_for_git(headers: &HeaderMap) -> Option<String> {
    if let Some(tok) = extract_bearer_token(headers) {
        return Some(tok.to_string());
    }
    let val = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = val.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = BASE64_STANDARD.decode(encoded.trim()).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (_user, pass) = text.split_once(':')?;
    if pass.is_empty() {
        None
    } else {
        Some(pass.to_string())
    }
}

/// Inspects Git smart-HTTP `git-receive-pack` pkt-line command headers and returns
/// all target ref names being updated.
pub fn parse_receive_pack_refs(body: &[u8]) -> Vec<String> {
    let mut refs = Vec::new();
    let mut offset = 0usize;

    while offset + 4 <= body.len() {
        let len_hex = match std::str::from_utf8(&body[offset..offset + 4]) {
            Ok(s) => s,
            Err(_) => break,
        };
        let pkt_len = match usize::from_str_radix(len_hex, 16) {
            Ok(n) => n,
            Err(_) => break,
        };
        if pkt_len == 0 {
            // Flush packet ends the command list before the packfile starts.
            break;
        }
        if pkt_len < 4 || offset + pkt_len > body.len() {
            break;
        }
        let payload = &body[offset + 4..offset + pkt_len];
        offset += pkt_len;

        // First command line may have `\0<capabilities>` appended.
        let before_nul = payload.split(|&b| b == 0).next().unwrap_or(payload);
        let Ok(line) = std::str::from_utf8(before_nul) else {
            continue;
        };
        let trimmed = line.trim_end_matches(&['\n', '\r'][..]);
        let mut parts = trimmed.splitn(3, ' ');
        let _old = parts.next();
        let _new = parts.next();
        if let Some(ref_name) = parts.next() {
            if !ref_name.is_empty() {
                refs.push(ref_name.to_string());
            }
        }
    }

    refs
}

/// Optional stateless smart-HTTP Git pass-through (`/git/{workspace_id}/{*rest}`).
///
/// PORT: Replace static `git_upstream_token` with a short-lived GitHub App or
/// Azure DevOps per-repo token minted from the workspace's immutable `repo_provider_id`.
pub async fn git_proxy_handler(
    State(state): State<ApiState>,
    Path((workspace_id, rest)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    req: Request,
) -> Response {
    let (Some(upstream_base), Some(upstream_token)) = (
        state.git_upstream_base_url.as_deref(),
        state.git_upstream_token.as_deref(),
    ) else {
        return ApiError::not_found("git pass-through is not configured").into_response();
    };

    let Some(token) = extract_pod_token_for_git(req.headers()) else {
        return ApiError::unauthorized("missing pod workspace token for git pass-through")
            .into_response();
    };
    let claims = match verify_pod_token(&state.jwt_secret, &token) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    if claims.ws_id != workspace_id {
        return ApiError::access_denied("pod token does not match requested workspace")
            .into_response();
    }

    let ws = match state.store.get_workspace_by_id(&workspace_id).await {
        Ok(Some(ws)) => ws,
        Ok(None) => return ApiError::not_found("workspace not found").into_response(),
        Err(e) => return ApiError::internal(e.to_string()).into_response(),
    };
    if ws.desired_state != WorkspaceDesiredState::Running || ws.generation != claims.generation {
        return ApiError::unauthorized("workspace token has been revoked").into_response();
    }

    let method = req.method().clone();
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);

    let body_bytes = match to_bytes(req.into_body(), MAX_RECEIVE_PACK_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return ApiError::invalid_input("git request body exceeds pass-through limit")
                .into_response();
        }
    };

    // Guard: reject direct pushes to refs/heads/main before forwarding upstream.
    if method == Method::POST && rest.ends_with("git-receive-pack") {
        let refs = parse_receive_pack_refs(&body_bytes);
        if refs.iter().any(|r| r == FORBIDDEN_REF) {
            return ApiError::access_denied("pushes to refs/heads/main are blocked")
                .with_hint("push to a feature branch and open a pull request")
                .into_response();
        }
    }

    let mut upstream_url = format!(
        "{}/{}",
        upstream_base.trim_end_matches('/'),
        rest.trim_start_matches('/')
    );
    if !query.is_empty() {
        let mut qs = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &query {
            qs.append_pair(k, v);
        }
        upstream_url.push('?');
        upstream_url.push_str(&qs.finish());
    }

    let mut builder = state
        .http_client
        .request(method, &upstream_url)
        .bearer_auth(upstream_token)
        .body(body_bytes);
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }

    let upstream_resp = match builder.send().await {
        Ok(r) => r,
        Err(err) => {
            return ApiError::runtime(format!("upstream git request failed: {err}"))
                .into_response();
        }
    };

    let status =
        StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = Response::builder().status(status);
    if let Some(ct) = upstream_resp.headers().get(header::CONTENT_TYPE) {
        response = response.header(header::CONTENT_TYPE, ct);
    }
    response
        .body(Body::from_stream(upstream_resp.bytes_stream()))
        .unwrap_or_else(|_| ApiError::internal("failed to stream git response").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt_line(s: &str) -> Vec<u8> {
        let total = s.len() + 4;
        let mut out = format!("{total:04x}").into_bytes();
        out.extend_from_slice(s.as_bytes());
        out
    }

    #[test]
    fn parses_receive_pack_refs_and_stops_at_flush() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&pkt_line(
            "0000000000000000000000000000000000000000 1111111111111111111111111111111111111111 refs/heads/main\0report-status\n",
        ));
        payload.extend_from_slice(&pkt_line(
            "0000000000000000000000000000000000000000 2222222222222222222222222222222222222222 refs/heads/feat/test\n",
        ));
        payload.extend_from_slice(b"0000PACKrawpackbytes");

        let refs = parse_receive_pack_refs(&payload);
        assert_eq!(refs, vec!["refs/heads/main", "refs/heads/feat/test"]);
    }
}
