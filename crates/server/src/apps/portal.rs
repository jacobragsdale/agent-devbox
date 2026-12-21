//! Server-rendered pages on the management origin: the confirmation page, the only place
//! a confirmation is decided, and the administrators' overview.
//!
//! Every response carries a strict Content Security Policy and no scripts; every
//! interpolated value is HTML-escaped. Bearer tokens are refused here, so a script using
//! the JSON API's credentials cannot reach these pages. A form post must look like a
//! top-level navigation from this origin (`Origin` and all four `Sec-Fetch-*` headers)
//! and carry a CSRF token that is in a per-subject `__Host-` cookie and in the form,
//! bound by HMAC to the subject, the actor and an expiry. These checks stop other sites
//! and API clients; they do not prove that a person clicked, since a program holding the
//! person's Kerberos credentials can send the same headers.

use agent_devbox_protocol::{
    app_routes, AccessScope, AppRole, AppState, ConfirmationKind, ConfirmationState, ErrorCode,
    PrincipalKind,
};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;

use crate::api_routes::{authenticate, map_store_err, ApiState};
use crate::apps::admin;
use crate::apps::confirm::{self, effective_state, Decision, GrantPayload};
use crate::apps::disks::held_view;
use crate::apps::overview::release_overview;
use crate::apps::release_store::ConfirmationRecord;
use crate::apps::routes::require_admin;
use crate::apps::store::AppRecord;
use crate::apps::web::{
    cookie, hmac_sha256, html_escape, origin_of, portal_headers, short_commit, short_digest,
};
use crate::auth::{constant_time_eq, CallerIdentity};
use crate::error::ApiError;

/// Prefix of the CSRF cookies; each subject (a confirmation, the admin page) has its own,
/// so two open pages do not overwrite each other's token.
pub const CSRF_COOKIE_PREFIX: &str = "__Host-adb-csrf-";
const ADMIN_PAUSE: &str = "/portal/admin/apps/{app}/pause";
const ADMIN_RESUME: &str = "/portal/admin/apps/{app}/resume";
const ADMIN_FORM_TTL_MINUTES: i64 = 15;

/// Portal routes with their own authentication layer and the security headers on every
/// response, authentication failures included.
pub fn routes(state: ApiState) -> Router<ApiState> {
    Router::new()
        .route(
            app_routes::PORTAL_CONFIRM,
            get(confirm_page).post(confirm_post),
        )
        .route(app_routes::PORTAL_ADMIN, get(admin_page))
        .route(ADMIN_PAUSE, post(admin_pause_post))
        .route(ADMIN_RESUME, post(admin_resume_post))
        .route_layer(axum::middleware::from_fn_with_state(state, authenticate))
        .route_layer(axum::middleware::from_fn(refuse_bearer))
        .layer(axum::middleware::map_response(portal_headers))
}

/// The portal takes browser credentials only (Kerberos, or the dev header in dev); a
/// bearer token is how scripts and the CLI call the API.
async fn refuse_bearer(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let bearer = req
        .headers()
        .get_all(header::AUTHORIZATION)
        .iter()
        .any(|v| {
            v.to_str()
                .map(|v| v.trim_start().to_ascii_lowercase().starts_with("bearer"))
                .unwrap_or(true)
        });
    if bearer {
        return message_page(
            StatusCode::FORBIDDEN,
            "Not allowed",
            "Open this page in a browser signed in to the management site.",
        );
    }
    next.run(req).await
}

// ---------------------------------------------------------------------------------------
// HTML
// ---------------------------------------------------------------------------------------

const STYLE: &str = "body{font-family:system-ui,sans-serif;max-width:60em;margin:2em auto;padding:0 1em;color:#1b1b1b}\
table{border-collapse:collapse;margin:1em 0}th,td{border:1px solid #ccc;padding:.35em .6em;text-align:left;vertical-align:top}\
th{background:#f3f3f3}.muted{color:#666}.warn{color:#8a3b00}\
button{font-size:1em;padding:.4em 1.2em;margin-right:.6em}form{display:inline}";

fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{t}</title><style>{STYLE}</style></head><body><h1>{t}</h1>{body}</body></html>",
        t = html_escape(title)
    );
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

fn message_page(status: StatusCode, title: &str, message: &str) -> Response {
    page(status, title, &format!("<p>{}</p>", html_escape(message)))
}

fn error_page(err: &ApiError) -> Response {
    let status = err.status();
    let title = match err.code {
        ErrorCode::NotFound => "Not found",
        ErrorCode::AccessDenied | ErrorCode::Unauthorized => "Not allowed",
        ErrorCode::Conflict => "This cannot be done now",
        ErrorCode::DirectoryUnavailable => "Try again shortly",
        _ => "Something went wrong",
    };
    message_page(status, title, &err.message)
}

fn when(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn row(label: &str, value_html: &str) -> String {
    format!(
        "<tr><th>{}</th><td>{value_html}</td></tr>",
        html_escape(label)
    )
}

// ---------------------------------------------------------------------------------------
// Request checks
// ---------------------------------------------------------------------------------------

fn csrf_mac(state: &ApiState, subject: &str, actor: &str, exp: i64) -> String {
    hex::encode(hmac_sha256(
        state.jwt_secret.as_bytes(),
        format!("adb-csrf|{subject}|{actor}|{exp}").as_bytes(),
    ))
}

/// `<expiry>.<HMAC over subject, actor and expiry>`.
pub fn csrf_token(state: &ApiState, subject: &str, actor: &str, exp: DateTime<Utc>) -> String {
    let exp = exp.timestamp();
    format!("{exp}.{}", csrf_mac(state, subject, actor, exp))
}

/// Cookie name for one subject: only ASCII alphanumerics of the subject, so the name is
/// always a valid token.
pub fn csrf_cookie_name(subject: &str) -> String {
    let clean: String = subject
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(64)
        .collect();
    format!("{CSRF_COOKIE_PREFIX}{clean}")
}

fn csrf_cookie(subject: &str, token: &str, exp: DateTime<Utc>) -> HeaderValue {
    let max_age = (exp - Utc::now()).num_seconds().max(0);
    HeaderValue::from_str(&format!(
        "{}={token}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={max_age}",
        csrf_cookie_name(subject)
    ))
    .unwrap_or_else(|_| HeaderValue::from_static(""))
}

/// The cookie and the form carry the same unexpired token, minted here for this subject
/// and this actor.
fn csrf_ok(
    state: &ApiState,
    headers: &HeaderMap,
    field: &str,
    subject: &str,
    actor: &str,
    now: DateTime<Utc>,
) -> bool {
    let Some(from_cookie) = cookie(headers, &csrf_cookie_name(subject)) else {
        return false;
    };
    if field.is_empty() || !constant_time_eq(from_cookie.as_bytes(), field.as_bytes()) {
        return false;
    }
    let Some((exp, mac)) = field.split_once('.') else {
        return false;
    };
    let Ok(exp) = exp.parse::<i64>() else {
        return false;
    };
    exp > now.timestamp()
        && constant_time_eq(
            csrf_mac(state, subject, actor, exp).as_bytes(),
            mac.as_bytes(),
        )
}

/// A form post must be a top-level navigation, started by the user, from a page of this
/// origin. Every header must be present: browsers that send none are not supported.
fn same_origin(state: &ApiState, headers: &HeaderMap) -> Result<(), Response> {
    let refuse = || {
        message_page(
            StatusCode::FORBIDDEN,
            "Not allowed",
            "This form must be sent from the management site itself, in a browser.",
        )
    };
    for (name, want) in [
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-user", "?1"),
        ("sec-fetch-dest", "document"),
    ] {
        if headers.get(name).and_then(|v| v.to_str().ok()) != Some(want) {
            return Err(refuse());
        }
    }
    let expected = origin_of(&state.app_settings.portal_url);
    let presented = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    match (expected, presented) {
        (Some(expected), Some(presented)) if expected == presented => Ok(()),
        _ => Err(refuse()),
    }
}

// ---------------------------------------------------------------------------------------
// Confirmation page
// ---------------------------------------------------------------------------------------

fn principals_html(payload: &GrantPayload) -> String {
    let items: Vec<String> = payload
        .principals
        .iter()
        .map(|p| {
            let kind = match p.kind {
                PrincipalKind::User => "person",
                PrincipalKind::Group => "group",
            };
            match &p.upn {
                Some(upn) => format!(
                    "<li>{} ({kind}, {})</li>",
                    html_escape(&p.display_name),
                    html_escape(upn)
                ),
                None => format!("<li>{} ({kind})</li>", html_escape(&p.display_name)),
            }
        })
        .collect();
    format!("<ul>{}</ul>", items.join(""))
}

fn scope_html(state: &ApiState, app: &AppRecord, scope: AccessScope) -> String {
    html_escape(&crate::apps::access::scope_words(state, app, scope))
}

/// The exact change and every value the confirmation is bound to. An approver sees the
/// audience and the data mode, nothing about code.
fn details_html(state: &ApiState, rec: &ConfirmationRecord, app: &AppRecord) -> String {
    let mut rows = vec![row(
        "App",
        &format!(
            "{} <span class=\"muted\">({})</span>",
            html_escape(&app.name),
            html_escape(&app.slug)
        ),
    )];
    rows.push(row("Change", &html_escape(&rec.summary)));
    match rec.kind {
        ConfirmationKind::Release | ConfirmationKind::Rollback => {
            let p = &rec.payload;
            if rec.kind == ConfirmationKind::Rollback {
                if let Some(from) = p["from"].as_u64() {
                    rows.push(row("From release", &from.to_string()));
                }
            }
            if let Some(n) = rec.release_number {
                rows.push(row("Release", &n.to_string()));
            }
            rows.push(row(
                "Commit",
                &html_escape(&short_commit(p["source_commit"].as_str().unwrap_or(""))),
            ));
            if let Some(d) = &rec.image_digest {
                rows.push(row("Image", &html_escape(&short_digest(d))));
            }
            rows.push(row("Target", "production"));
            if let Some(host) = p["prod_host"].as_str() {
                rows.push(row("Address", &html_escape(&format!("https://{host}"))));
            }
        }
        ConfirmationKind::Grant | ConfirmationKind::AudienceApproval => {
            if let Ok(payload) = serde_json::from_value::<GrantPayload>(rec.payload.clone()) {
                rows.push(row("Where", &scope_html(state, app, payload.scope)));
                rows.push(row("Who is added", &principals_html(&payload)));
                if rec.kind == ConfirmationKind::AudienceApproval {
                    rows.push(row("Owner", &html_escape(&app.owner_upn)));
                    rows.push(row("Data mode", &html_escape(&payload.data_mode)));
                }
            }
        }
    }
    rows.push(row(
        "Who must act",
        &match rec.required_role {
            AppRole::Owner => format!("the owner, {}", html_escape(&app.owner_upn)),
            _ => "an approver who does not own the app".into(),
        },
    ));
    rows.push(row("Requested by", &html_escape(&rec.requested_by_upn)));
    rows.push(row("Expires", &html_escape(&when(rec.expires_at))));
    format!("<table>{}</table>", rows.join(""))
}

fn state_words(state: ConfirmationState) -> &'static str {
    match state {
        ConfirmationState::Pending => "waiting for a decision",
        ConfirmationState::Confirmed => "confirmed",
        ConfirmationState::Rejected => "rejected",
        ConfirmationState::Expired => "expired; ask for it again",
        ConfirmationState::Superseded => "no longer valid because something changed; ask again",
    }
}

fn title_of(kind: ConfirmationKind) -> &'static str {
    match kind {
        ConfirmationKind::Release => "Publish to production",
        ConfirmationKind::Rollback => "Return production to an earlier release",
        ConfirmationKind::Grant => "Add viewers",
        ConfirmationKind::AudienceApproval => "Approve a production audience",
    }
}

async fn confirm_page(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Response {
    let (rec, app) = match confirm::load_for(&state, &caller, &id).await {
        Ok(found) => found,
        Err(err) => return error_page(&err),
    };
    let now = Utc::now();
    let current = effective_state(&rec, now);
    let can_act = match confirm::may_act(&state, &caller, &rec, &app).await {
        Ok(can) => can,
        Err(err) => return error_page(&err),
    };
    let mut body = details_html(&state, &rec, &app);
    body.push_str(&format!(
        "<p>State: <strong>{}</strong></p>",
        html_escape(state_words(current))
    ));
    if app.state == AppState::Paused {
        body.push_str("<p class=\"warn\">The app is paused by an administrator; nothing can be confirmed.</p>");
    }
    let token = csrf_token(&state, &rec.id, &caller.principal_id, rec.expires_at);
    let can_decide = current == ConfirmationState::Pending && can_act;
    if can_decide {
        body.push_str(&format!(
            "<form method=\"post\" action=\"/portal/confirm/{id}\"><input type=\"hidden\" name=\"csrf\" value=\"{token}\"><button type=\"submit\" name=\"decision\" value=\"confirm\">Confirm</button><button type=\"submit\" name=\"decision\" value=\"reject\">Reject</button></form>",
            id = html_escape(&rec.id),
            token = html_escape(&token),
        ));
    } else if current == ConfirmationState::Pending {
        body.push_str("<p class=\"muted\">You can look at this request but not decide it.</p>");
    }
    let mut response = page(StatusCode::OK, title_of(rec.kind), &body);
    if can_decide {
        response.headers_mut().insert(
            header::SET_COOKIE,
            csrf_cookie(&rec.id, &token, rec.expires_at),
        );
    }
    response
}

#[derive(Debug, Default, Deserialize)]
struct DecisionForm {
    #[serde(default)]
    decision: String,
    #[serde(default)]
    csrf: String,
}

async fn confirm_post(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<DecisionForm>,
) -> Response {
    if let Err(refused) = same_origin(&state, &headers) {
        return refused;
    }
    let confirm = match form.decision.as_str() {
        "confirm" => true,
        "reject" => false,
        _ => {
            return message_page(
                StatusCode::BAD_REQUEST,
                "Unknown decision",
                "Choose Confirm or Reject.",
            )
        }
    };
    let (rec, app) = match confirm::load_for(&state, &caller, &id).await {
        Ok(found) => found,
        Err(err) => return error_page(&err),
    };
    if !csrf_ok(
        &state,
        &headers,
        &form.csrf,
        &rec.id,
        &caller.principal_id,
        Utc::now(),
    ) {
        state
            .record_audit(
                &caller.principal_id,
                &caller.upn,
                None,
                "app.confirmation.decide",
                false,
                serde_json::json!({ "app_id": app.id, "confirmation_id": rec.id, "reason": "csrf" }),
            )
            .await;
        return message_page(
            StatusCode::FORBIDDEN,
            "Not allowed",
            "This form expired or did not come from this page. Open the confirmation link again.",
        );
    }
    match confirm::decide(&state, &caller, &id, confirm).await {
        Ok(Decision::Applied(r)) => message_page(
            StatusCode::OK,
            "Confirmed",
            match r.kind {
                ConfirmationKind::Release | ConfirmationKind::Rollback => {
                    "Production is switching now; it serves the new release within a few minutes."
                }
                _ => "The viewers are added.",
            },
        ),
        Ok(Decision::Waiting(_)) => message_page(
            StatusCode::OK,
            "Confirmed",
            "Your part is done. The change applies once the other confirmation is also complete.",
        ),
        Ok(Decision::Rejected(_)) => {
            message_page(StatusCode::OK, "Rejected", "Nothing was changed.")
        }
        Ok(Decision::Superseded(_)) => message_page(
            StatusCode::CONFLICT,
            "No longer valid",
            "Something this request depends on changed since it was made. Nothing was changed; ask for it again.",
        ),
        Ok(Decision::Expired(_)) => message_page(
            StatusCode::GONE,
            "Expired",
            "This request expired. Nothing was changed; ask for it again.",
        ),
        Ok(Decision::NotPending(r)) => message_page(
            StatusCode::CONFLICT,
            "Already decided",
            &format!("This request is {}.", state_words(r.state)),
        ),
        Err(err) => error_page(&err),
    }
}

// ---------------------------------------------------------------------------------------
// Administrators
// ---------------------------------------------------------------------------------------

const ADMIN_SUBJECT: &str = "portal-admin";

async fn admin_page(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
) -> Response {
    if let Err(err) = require_admin(&state, &caller).await {
        return error_page(&err);
    }
    match render_admin(&state, &caller).await {
        Ok(response) => response,
        Err(err) => error_page(&err),
    }
}

async fn render_admin(state: &ApiState, caller: &CallerIdentity) -> Result<Response, ApiError> {
    let list = admin::admin_list(state).await?;
    let exp = Utc::now() + Duration::minutes(ADMIN_FORM_TTL_MINUTES);
    let token = csrf_token(state, ADMIN_SUBJECT, &caller.principal_id, exp);
    let token_html = html_escape(&token);
    let apps = state
        .apps
        .list_apps()
        .await
        .map_err(crate::apps::app_store_err)?;
    let mut body = String::new();
    if let Some(since) = list.restore_pending_since {
        body.push_str(&format!(
            "<p class=\"warn\" id=\"restore-pending\">The database was restored from a backup ({}). Only owners can open their apps, and no confirmation can be made, until you run <code>agent-devbox admin reconcile</code>.</p>",
            html_escape(&when(since))
        ));
    }
    body.push_str(
        "<h2>Apps</h2><table><tr><th>App</th><th>Owner</th><th>SBU</th><th>State</th><th>Addresses</th><th>Live release</th><th>Template</th><th>Reviews</th><th>Prod grants</th><th>Held disks</th><th>Needs reconcile</th><th>Action</th></tr>",
    );
    for row in &list.base.apps {
        let summary = &row.app;
        let Some(app) = apps.iter().find(|a| a.id == summary.id) else {
            continue;
        };
        let overview = release_overview(state, app).await?;
        let mut urls: Vec<String> = Vec::new();
        if let Some(url) = &summary.prod_url {
            urls.push(html_escape(url));
        }
        for review in &overview.reviews {
            if let Some(url) = &review.dev.url {
                urls.push(format!("review {}: {}", review.number, html_escape(url)));
            }
        }
        let live = match &row.live {
            Some(live) => format!(
                "{} <span class=\"muted\">{} {}</span>",
                live.number,
                html_escape(&short_commit(&live.source_commit)),
                html_escape(
                    &live
                        .image_digest
                        .as_deref()
                        .map(short_digest)
                        .unwrap_or_default()
                )
            ),
            None => "<span class=\"muted\">none</span>".into(),
        };
        let state_html = match (summary.state, &app.pause_reason) {
            (AppState::Paused, Some(reason)) => format!("paused: {}", html_escape(reason)),
            (AppState::Paused, None) => "paused".into(),
            (AppState::Active, _) => "active".into(),
        };
        let unknown = list
            .needs_reconcile
            .iter()
            .filter(|u| u.app_id == app.id)
            .count();
        let slug = html_escape(&app.slug);
        let action = match summary.state {
            AppState::Active => format!(
                "<form method=\"post\" action=\"/portal/admin/apps/{slug}/pause\"><input type=\"hidden\" name=\"csrf\" value=\"{token_html}\"><input name=\"reason\" placeholder=\"reason\" required maxlength=\"500\"><button type=\"submit\">Pause</button></form>"
            ),
            AppState::Paused => format!(
                "<form method=\"post\" action=\"/portal/admin/apps/{slug}/resume\"><input type=\"hidden\" name=\"csrf\" value=\"{token_html}\"><button type=\"submit\">Resume</button></form>"
            ),
        };
        body.push_str(&format!(
            "<tr><td>{} <span class=\"muted\">({slug})</span></td><td>{}</td><td>{}</td><td>{state_html}</td><td>{}</td><td>{live}</td><td>{} {}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{action}</td></tr>",
            html_escape(&summary.name),
            html_escape(&summary.owner_upn),
            html_escape(&summary.sbu),
            urls.join("<br>"),
            html_escape(&summary.template),
            html_escape(&summary.template_version),
            row.reviews,
            row.prod_grants,
            row.held_volumes,
            if unknown > 0 { format!("<span class=\"warn\">needs reconcile ({unknown})</span>") } else { String::new() },
        ));
    }
    body.push_str("</table>");

    let held: Vec<_> = state
        .store
        .list_held_workspaces(None)
        .await
        .map_err(map_store_err)?
        .iter()
        .filter_map(held_view)
        .collect();
    body.push_str("<h2>Held disks</h2>");
    if held.is_empty() {
        body.push_str("<p class=\"muted\">None.</p>");
    } else {
        body.push_str("<table><tr><th>Workspace</th><th>App</th><th>Owner</th><th>Held since</th><th>Disposed after</th><th>Reason</th></tr>");
        for h in &held {
            body.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                html_escape(&h.workspace_id),
                html_escape(&h.app_id),
                html_escape(&h.owner_upn),
                html_escape(&when(h.held_at)),
                html_escape(&when(h.held_until)),
                html_escape(&h.reason),
            ));
        }
        body.push_str("</table>");
    }
    if !list.needs_reconcile.is_empty() {
        body.push_str("<h2>Deployments the database does not know</h2><p>Run <code>agent-devbox admin reconcile</code>.</p><table><tr><th>Target</th><th>App</th><th>Release</th><th>Revision</th><th>State</th></tr>");
        for u in &list.needs_reconcile {
            body.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{:?}</td></tr>",
                html_escape(u.target.as_str()),
                html_escape(&u.app_id),
                u.release_number,
                u.revision,
                u.state
            ));
        }
        body.push_str("</table>");
    }
    let mut response = page(StatusCode::OK, "App administration", &body);
    response
        .headers_mut()
        .insert(header::SET_COOKIE, csrf_cookie(ADMIN_SUBJECT, &token, exp));
    Ok(response)
}

#[derive(Debug, Default, Deserialize)]
struct AdminForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    reason: String,
}

async fn admin_post(
    state: &ApiState,
    caller: &CallerIdentity,
    headers: &HeaderMap,
    form: &AdminForm,
) -> Result<(), Response> {
    same_origin(state, headers)?;
    if let Err(err) = require_admin(state, caller).await {
        return Err(error_page(&err));
    }
    if !csrf_ok(
        state,
        headers,
        &form.csrf,
        ADMIN_SUBJECT,
        &caller.principal_id,
        Utc::now(),
    ) {
        return Err(message_page(
            StatusCode::FORBIDDEN,
            "Not allowed",
            "This form expired or did not come from this page. Reload the page.",
        ));
    }
    Ok(())
}

fn back_to_admin() -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, app_routes::PORTAL_ADMIN)],
    )
        .into_response()
}

async fn admin_pause_post(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    headers: HeaderMap,
    Form(form): Form<AdminForm>,
) -> Response {
    if let Err(refused) = admin_post(&state, &caller, &headers, &form).await {
        return refused;
    }
    match admin::pause(&state, &caller, &key, &form.reason).await {
        Ok(_) => back_to_admin(),
        Err(err) => error_page(&err),
    }
}

async fn admin_resume_post(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    headers: HeaderMap,
    Form(form): Form<AdminForm>,
) -> Response {
    if let Err(refused) = admin_post(&state, &caller, &headers, &form).await {
        return refused;
    }
    match admin::resume(&state, &caller, &key).await {
        Ok(_) => back_to_admin(),
        Err(err) => error_page(&err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_words_cover_every_state() {
        for s in [
            ConfirmationState::Pending,
            ConfirmationState::Confirmed,
            ConfirmationState::Rejected,
            ConfirmationState::Expired,
            ConfirmationState::Superseded,
        ] {
            assert!(!state_words(s).is_empty());
        }
    }
}
