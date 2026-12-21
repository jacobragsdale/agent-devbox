//! The writer session: one chat at a time may write to an app.
//!
//! `app_open` takes the session. A second chat gets `writer_session_active` until it asks
//! to take over; taking over cuts the first chat's SSH connections. Tunnel tickets and SSH
//! certificates for an app workspace require the live session ID, so a replaced chat
//! cannot reconnect; a ticket names the session, and the relay checks it is still the live
//! one before connecting.
//!
//! A session ID carries an HMAC over the app ID, so a refusal can tell a chat whose session
//! for this app was replaced from one that never held it, without storing past IDs.

use agent_devbox_protocol::{limits, reasons, EDITOR_SESSION_HEADER};
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use uuid::Uuid;

use crate::api_routes::ApiState;
use crate::apps::app_store_err;
use crate::apps::store::AppRecord;
use crate::apps::web::hmac_sha256;
use crate::auth::constant_time_eq;
use crate::error::ApiError;
use crate::store::{StoreError, WorkspaceRecord};

const SESSION_LABEL: &str = "adb-writer-session";

fn session_mac(secret: &str, app_id: &str, nonce: &str) -> String {
    let message = format!("{SESSION_LABEL}\n{app_id}\n{nonce}");
    hex::encode(&hmac_sha256(secret.as_bytes(), message.as_bytes())[..16])
}

/// `es-<nonce>-<MAC over the app ID and nonce>`.
pub fn new_session_id(secret: &str, app_id: &str) -> String {
    let nonce = Uuid::new_v4().simple().to_string();
    let mac = session_mac(secret, app_id, &nonce);
    format!("es-{nonce}-{mac}")
}

/// The ID was issued by this server for `app_id`, at some time.
pub fn issued_for(secret: &str, app_id: &str, session_id: &str) -> bool {
    let Some((nonce, mac)) = session_id
        .strip_prefix("es-")
        .and_then(|rest| rest.split_once('-'))
    else {
        return false;
    };
    constant_time_eq(
        session_mac(secret, app_id, nonce).as_bytes(),
        mac.as_bytes(),
    )
}

pub fn session_expiry(now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::minutes(limits::EDITOR_SESSION_TTL_MINUTES)
}

pub fn same_session(a: &str, b: &str) -> bool {
    constant_time_eq(a.as_bytes(), b.as_bytes())
}

pub fn presented_session(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(EDITOR_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Allows a tunnel ticket or SSH certificate for `ws` only to the chat that holds the
/// app's live writer session, and returns that session's ID. Standalone workspaces need
/// no session (`None`).
pub async fn require_writer_session(
    state: &ApiState,
    ws: &WorkspaceRecord,
    headers: &HeaderMap,
) -> Result<Option<String>, ApiError> {
    let Some(app_id) = ws.app_id.as_deref() else {
        return Ok(None);
    };
    let app = state
        .apps
        .get_app(app_id)
        .await
        .map_err(app_store_err)?
        .ok_or_else(|| ApiError::not_found("app not found"))?;
    require_live_session(state, &app, headers).map(Some)
}

/// The ID of the app's live writer session, when `headers` name it.
pub fn require_live_session(
    state: &ApiState,
    app: &AppRecord,
    headers: &HeaderMap,
) -> Result<String, ApiError> {
    let live = app.live_session(Utc::now());
    let presented = presented_session(headers);
    if let (Some(session), Some(presented)) = (live, presented) {
        if same_session(&session.id, presented) {
            return Ok(session.id.clone());
        }
    }
    let replaced = presented.is_some_and(|p| issued_for(&state.jwt_secret, &app.id, p));
    let (reason, message) = if replaced {
        (
            reasons::WRITER_SESSION_REPLACED,
            format!(
                "this chat's writer session for `{}` was replaced or has ended",
                app.slug
            ),
        )
    } else {
        (
            reasons::WRITER_SESSION_ACTIVE,
            format!(
                "this chat does not hold the writer session for `{}`",
                app.slug
            ),
        )
    };
    Err(ApiError::conflict(message)
        .with_hint("Another chat may have taken over. `app_open` opens the app again.")
        .with_details(json!({
            "reason": reason,
            "app_id": app.id,
            "holder_upn": live.map(|s| s.holder_upn.clone()),
        })))
}

/// The relay's check before it connects a new tunnel: an app workspace's ticket must name
/// the app's live writer session. Standalone workspaces pass.
pub async fn ticket_session_is_live(
    state: &ApiState,
    workspace_id: &str,
    editor_session: Option<&str>,
) -> anyhow::Result<bool> {
    let Some(ws) = state.store.get_workspace_by_id(workspace_id).await? else {
        return Ok(false);
    };
    let Some(app_id) = ws.app_id.as_deref() else {
        return Ok(true);
    };
    let Some(app) = state.apps.get_app(app_id).await? else {
        return Ok(false);
    };
    Ok(match (app.live_session(Utc::now()), editor_session) {
        (Some(live), Some(named)) => same_session(&live.id, named),
        _ => false,
    })
}

/// Helper activity (a save, a status) keeps a live session from expiring. Never
/// revives an expired one.
pub async fn extend_for_activity(state: &ApiState, app_id: &str) {
    let now = Utc::now();
    if let Err(err) = state
        .apps
        .extend_editor_session(app_id, now, session_expiry(now))
        .await
    {
        tracing::warn!(app_id = %app_id, error = %err, "could not extend the writer session");
    }
}

/// Ends whatever writer session `app_id` has. Used when its workspace stops or goes away,
/// so the next `app_open` is not refused on behalf of a chat that has nothing to write to.
pub async fn clear_writer_session(state: &ApiState, app_id: &str) -> Result<(), ApiError> {
    for _ in 0..3 {
        let Some(app) = state.apps.get_app(app_id).await.map_err(app_store_err)? else {
            return Ok(());
        };
        let Some(current) = app.editor_session else {
            return Ok(());
        };
        match state
            .apps
            .set_editor_session(app_id, Some(&current.id), None)
            .await
        {
            Ok(_) => return Ok(()),
            // Opened again between the read and the write: clear the new one too.
            Err(StoreError::Conflict(_)) => continue,
            Err(err) => return Err(app_store_err(err)),
        }
    }
    Err(ApiError::conflict(
        "the writer session kept changing; try again",
    ))
}
