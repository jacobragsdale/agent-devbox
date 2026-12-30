//! Forward authentication for app origins. The gateway proxy asks `authz` about every
//! request; the API answers from PostgreSQL and the directory, never from anything the
//! browser sends except its session cookie.
//!
//! Sign-in starts and ends on the app origin. `/_perch/login` sets a short-lived pre-login
//! cookie and sends the browser to the management site with a `state` that binds the host
//! to that cookie; the management site mints a single-use code for that host and cookie;
//! `/_perch/callback` accepts the code only from the browser holding the cookie. A sign-in
//! link made in one browser therefore cannot sign another browser in, and a session for
//! one host is refused on every other.
//!
//! `authz` never sets a cookie on any status, since a proxy may copy one onto the app's
//! response. Cookies are set only on `/_perch/*`.

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::{Duration, Utc};
use perch_protocol::{app_routes, AccessScope, AppState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api_routes::ApiState;
use crate::apps::access::decide_view;
use crate::apps::app_store_err;
use crate::apps::store::AppRecord;
use crate::apps::web::{cookie, hmac_sha256, html_escape, normalize_host, random_hex};
use crate::auth::{
    constant_time_eq, sign_token, verify_token, CallerIdentity, DirectoryError, Token,
    TOKEN_LEEWAY_SECS,
};
use crate::error::ApiError;

pub const SESSION_COOKIE: &str = "__Host-perch-session";
pub const PRELOGIN_COOKIE: &str = "__Host-perch-prelogin";
pub const SECRET_HEADER: &str = "x-perch-gateway-secret";
pub const USER_HEADER: &str = "x-perch-user";
const SESSION_KIND: &str = "gateway-session";
const CODE_KIND: &str = "gateway-code";
const STATE_LABEL: &str = "perch-gateway-prelogin";
const SESSION_TTL_HOURS: i64 = 8;
const CODE_TTL_SECS: i64 = 60;
const PRELOGIN_TTL_SECS: i64 = 600;

/// Routes the proxy and app origins reach without user authentication.
pub fn public_routes(router: Router<ApiState>) -> Router<ApiState> {
    router
        .route(app_routes::GATEWAY_AUTHZ, get(authz_handler))
        .route(app_routes::GATEWAY_APP_LOGIN, get(app_login_handler))
        .route(app_routes::GATEWAY_CALLBACK, get(callback_handler))
        .route(app_routes::GATEWAY_LOGOUT, get(logout_handler))
}

/// The sign-in hop on the management site, behind normal authentication.
pub fn user_routes(router: Router<ApiState>) -> Router<ApiState> {
    router.route(app_routes::GATEWAY_LOGIN, get(login_handler))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GatewayClaims {
    sub: String,
    upn: String,
    /// The one app origin it is good for.
    host: String,
    /// Code only: SHA-256 of the pre-login cookie of the browser that started sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nh: Option<String>,
}

fn sign(
    state: &ApiState,
    kind: &str,
    ttl: Duration,
    claims: GatewayClaims,
) -> Result<String, ApiError> {
    sign_token(&state.jwt_secret, kind, Utc::now() + ttl, claims)
}

/// Valid only for `kind` and exactly `host`.
fn verify(state: &ApiState, kind: &str, token: &str, host: &str) -> Option<Token<GatewayClaims>> {
    verify_token::<GatewayClaims>(&state.jwt_secret, kind, token).filter(|t| t.body.host == host)
}

fn nonce_hash(nonce: &str) -> String {
    hex::encode(Sha256::digest(nonce.as_bytes()))
}

fn state_mac(state: &ApiState, host: &str, nh: &str, exp: i64) -> String {
    let message = format!("{STATE_LABEL}\n{host}\n{nh}\n{exp}");
    hex::encode(hmac_sha256(state.jwt_secret.as_bytes(), message.as_bytes()))
}

/// `<nonce hash>.<expiry>.<HMAC over host, nonce hash and expiry>`.
fn make_state(state: &ApiState, host: &str, nh: &str, exp: i64) -> String {
    format!("{nh}.{exp}.{}", state_mac(state, host, nh, exp))
}

/// The nonce hash a valid, unexpired `state` for `host` carries.
fn check_state(state: &ApiState, host: &str, raw: &str) -> Option<String> {
    let mut parts = raw.split('.');
    let (nh, exp, mac) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || nh.len() != 64 || !nh.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let exp: i64 = exp.parse().ok()?;
    let expected = state_mac(state, host, nh, exp);
    (constant_time_eq(expected.as_bytes(), mac.as_bytes()) && exp > Utc::now().timestamp())
        .then(|| nh.to_string())
}

/// What a host serves.
pub struct HostTarget {
    pub app: AppRecord,
    pub view: HostView,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostView {
    /// A release, shown to whoever the grants allow.
    Release(AccessScope),
    /// The owner's working copy. Nobody else, whatever they were granted.
    Preview,
}

/// Maps an app origin to its app and what it shows: a review host exactly,
/// `<slug>-preview.<review domain>` or `<slug>.<prod-domain>`. Anything else is unknown.
pub async fn resolve_host(state: &ApiState, host: &str) -> Result<Option<HostTarget>, ApiError> {
    if let Some(release) = state
        .apps
        .find_release_by_dev_host(host)
        .await
        .map_err(app_store_err)?
    {
        let app = state
            .apps
            .get_app(&release.app_id)
            .await
            .map_err(app_store_err)?;
        return Ok(app.map(|app| HostTarget {
            app,
            view: HostView::Release(AccessScope::Review {
                release: release.number,
            }),
        }));
    }
    let preview = state
        .app_settings
        .apps_dev_domain
        .as_deref()
        .and_then(|domain| single_label(host, domain))
        .and_then(|label| label.strip_suffix("-preview"));
    if let Some(slug) = preview {
        let app = state.apps.get_app(slug).await.map_err(app_store_err)?;
        return Ok(app.filter(|a| a.slug == slug).map(|app| HostTarget {
            app,
            view: HostView::Preview,
        }));
    }
    let Some(label) = state
        .app_settings
        .apps_prod_domain
        .as_deref()
        .and_then(|domain| single_label(host, domain))
    else {
        return Ok(None);
    };
    let app = state
        .apps
        .get_app(label)
        .await
        .map_err(app_store_err)?
        .filter(|a| a.slug == label);
    Ok(app.map(|app| HostTarget {
        app,
        view: HostView::Release(AccessScope::Prod),
    }))
}

fn single_label<'a>(host: &'a str, domain: &str) -> Option<&'a str> {
    host.strip_suffix(domain)
        .and_then(|h| h.strip_suffix('.'))
        .filter(|label| !label.is_empty() && !label.contains('.'))
}

/// Shaped like an app origin: one label under the review or the production domain.
/// Whether an app is there is not looked up, so sign-in answers alike for both.
fn app_shaped(state: &ApiState, host: &str) -> bool {
    [
        state.app_settings.apps_dev_domain.as_deref(),
        state.app_settings.apps_prod_domain.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|domain| single_label(host, domain).is_some())
}

fn plain(status: StatusCode, body: &str) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body.to_string(),
    )
        .into_response()
}

fn html(status: StatusCode, title: &str, body_html: &str) -> Response {
    let page = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{}</title></head><body style=\"font-family:sans-serif;max-width:40em;margin:3em auto\"><h1>{}</h1>{body_html}</body></html>",
        html_escape(title),
        html_escape(title)
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
            ),
        ],
        page,
    )
        .into_response()
}

fn redirect(location: &str, body: &str) -> Result<Response, ApiError> {
    let mut response = plain(StatusCode::FOUND, body);
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(location).map_err(|_| ApiError::internal("unusable redirect"))?,
    );
    Ok(response)
}

fn set_cookie(response: &mut Response, value: &str) -> Result<(), ApiError> {
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(value).map_err(|e| ApiError::internal(e.to_string()))?,
    );
    Ok(())
}

fn forwarded_host(headers: &HeaderMap, fallback_to_host: bool) -> Option<String> {
    let raw = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            fallback_to_host
                .then(|| headers.get(header::HOST).and_then(|v| v.to_str().ok()))
                .flatten()
        })?;
    // A proxy chain may append hosts; the first is the one the browser asked for.
    normalize_host(raw.split(',').next()?.trim())
}

fn gateway_secret_ok(state: &ApiState, headers: &HeaderMap) -> bool {
    match &state.app_settings.gateway_secret {
        Some(secret) => headers
            .get(SECRET_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| secret.matches(v)),
        None => state.dev_auth,
    }
}

fn url_encode(raw: &str) -> String {
    url::form_urlencoded::byte_serialize(raw.as_bytes()).collect()
}

/// The one refusal for an unknown host, a paused app and a person without access, so the
/// answer says nothing about which apps exist or who owns them.
fn denied() -> Response {
    html(
        StatusCode::FORBIDDEN,
        "You do not have access",
        "<p>This page is shared by invitation. If you expected to see it, ask the person who sent you the link.</p>",
    )
}

/// `GET /gateway/v1/authz`: 200 with `X-Perch-User` and an empty `Cookie` to allow; 302 or
/// 401 to sign in; 403 to refuse. Never `Set-Cookie`.
async fn authz_handler(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let mut response = match authz(&state, &headers).await {
        Ok(response) => response,
        Err(err) => err.into_response(),
    };
    response.headers_mut().remove(header::SET_COOKIE);
    response
}

async fn authz(state: &ApiState, headers: &HeaderMap) -> Result<Response, ApiError> {
    // The body says nothing about why, so a misconfigured proxy is found in its own log.
    if !gateway_secret_ok(state, headers) {
        return Ok(plain(StatusCode::FORBIDDEN, "forbidden"));
    }
    let Some(host) = forwarded_host(headers, false) else {
        return Ok(plain(StatusCode::FORBIDDEN, "forbidden"));
    };
    // A service worker would keep serving cached pages to a viewer after removal.
    if headers
        .get("service-worker")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("script"))
    {
        return Ok(plain(StatusCode::FORBIDDEN, "forbidden"));
    }
    let session = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.split_once('='))
        .filter(|(name, _)| name.trim() == SESSION_COOKIE)
        .find_map(|(_, value)| verify(state, SESSION_KIND, value.trim(), &host));
    // The sign-in answer comes before the host is looked up: a stranger learns nothing
    // about which hosts are apps.
    let Some(session) = session else {
        let method = headers
            .get("x-forwarded-method")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("GET")
            .to_ascii_uppercase();
        if method != "GET" && method != "HEAD" {
            return Ok(plain(StatusCode::UNAUTHORIZED, "sign-in required"));
        }
        let uri = headers
            .get("x-forwarded-uri")
            .and_then(|v| v.to_str().ok())
            .and_then(safe_relative)
            .unwrap_or("/");
        return redirect(
            &format!(
                "https://{host}{}?rd={}",
                app_routes::GATEWAY_APP_LOGIN,
                url_encode(uri)
            ),
            "sign-in required",
        );
    };
    let Some(target) = resolve_host(state, &host).await? else {
        return Ok(denied());
    };
    if target.app.state != AppState::Active {
        return Ok(denied());
    }
    let person = match state
        .directory
        .lookup_by_principal_id(&session.body.sub)
        .await
    {
        Ok(person) => person,
        Err(DirectoryError::NotFound(_)) => return Ok(denied()),
        Err(err) => return Err(err.into()),
    };
    let allowed = match target.view {
        HostView::Release(scope) => {
            decide_view(state, &target.app, scope, &person, Utc::now())
                .await?
                .allowed
        }
        HostView::Preview => person.enabled && person.principal_id == target.app.owner_id,
    };
    if !allowed {
        return Ok(denied());
    }
    let mut response = plain(StatusCode::OK, "ok");
    let user = HeaderValue::from_str(&person.upn)
        .map_err(|_| ApiError::internal("user name is not a valid header value"))?;
    response.headers_mut().insert(USER_HEADER, user);
    // Empty: the proxy replaces the browser's `Cookie` with this, so the app never sees one.
    response
        .headers_mut()
        .insert(header::COOKIE, HeaderValue::from_static(""));
    Ok(response)
}

/// Only a path on this origin: one leading `/`, never `//` or `/\`.
fn safe_relative(rd: &str) -> Option<&str> {
    let ok = rd.starts_with('/')
        && !rd.starts_with("//")
        && !rd.starts_with("/\\")
        && !rd.chars().any(|c| c.is_control());
    ok.then_some(rd)
}

/// Where to go after sign-in: a path on this origin. Anything else is `/`.
fn return_path(rd: Option<&str>) -> &str {
    rd.map(str::trim).and_then(safe_relative).unwrap_or("/")
}

#[derive(Debug, Default, Deserialize)]
struct AppLoginQuery {
    #[serde(default)]
    rd: Option<String>,
}

/// `GET /_perch/login` on an app origin: sets the pre-login cookie and sends the browser to
/// sign in on the management site.
async fn app_login_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<AppLoginQuery>,
) -> Response {
    match app_login(&state, &headers, query.rd.as_deref()).await {
        Ok(response) => response,
        Err(err) => err.into_response(),
    }
}

async fn app_login(
    state: &ApiState,
    headers: &HeaderMap,
    rd: Option<&str>,
) -> Result<Response, ApiError> {
    let Some(host) = forwarded_host(headers, true).filter(|h| app_shaped(state, h)) else {
        return Ok(plain(StatusCode::BAD_REQUEST, "unknown host"));
    };
    let path = return_path(rd);
    let nonce = random_hex(32);
    let nh = nonce_hash(&nonce);
    let exp = Utc::now().timestamp() + PRELOGIN_TTL_SECS;
    let location = format!(
        "{}{}?host={}&rd={}&state={}",
        state.app_settings.portal_url,
        app_routes::GATEWAY_LOGIN,
        url_encode(&host),
        url_encode(path),
        url_encode(&make_state(state, &host, &nh, exp))
    );
    let mut response = redirect(&location, "sign in to continue")?;
    set_cookie(
        &mut response,
        &format!(
            "{PRELOGIN_COOKIE}={nonce}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={PRELOGIN_TTL_SECS}"
        ),
    )?;
    Ok(response)
}

#[derive(Debug, Default, Deserialize)]
struct LoginQuery {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    rd: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

/// `GET /gateway/v1/login?host=&rd=&state=` on the management site, for a signed-in
/// person: mints a code for exactly that host and that browser's pre-login cookie.
async fn login_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Query(query): Query<LoginQuery>,
) -> Response {
    match login(&state, &caller, query) {
        Ok(response) => response,
        Err(err) => err.into_response(),
    }
}

fn login(
    state: &ApiState,
    caller: &CallerIdentity,
    query: LoginQuery,
) -> Result<Response, ApiError> {
    let bad =
        || ApiError::invalid_input("this sign-in link is invalid or expired; open the app again");
    let host = query
        .host
        .as_deref()
        .and_then(normalize_host)
        .filter(|h| app_shaped(state, h))
        .ok_or_else(bad)?;
    let nh = query
        .state
        .as_deref()
        .and_then(|raw| check_state(state, &host, raw))
        .ok_or_else(bad)?;
    let path = return_path(query.rd.as_deref());
    let code = sign(
        state,
        CODE_KIND,
        Duration::seconds(CODE_TTL_SECS),
        GatewayClaims {
            sub: caller.principal_id.clone(),
            upn: caller.upn.clone(),
            host: host.clone(),
            nh: Some(nh),
        },
    )?;
    redirect(
        &format!(
            "https://{host}{}?code={}&rd={}",
            app_routes::GATEWAY_CALLBACK,
            url_encode(&code),
            url_encode(path)
        ),
        "continue to the app",
    )
}

#[derive(Debug, Default, Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    rd: Option<String>,
}

/// `GET /_perch/callback` on an app origin: trades a code for this host's session cookie.
async fn callback_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    match callback(&state, &headers, query).await {
        Ok(response) => response,
        Err(err) => err.into_response(),
    }
}

async fn callback(
    state: &ApiState,
    headers: &HeaderMap,
    query: CallbackQuery,
) -> Result<Response, ApiError> {
    let Some(host) = forwarded_host(headers, true).filter(|h| app_shaped(state, h)) else {
        return Ok(plain(StatusCode::BAD_REQUEST, "unknown host"));
    };
    let rd = return_path(query.rd.as_deref());
    let Some(code) = query
        .code
        .as_deref()
        .and_then(|code| verify(state, CODE_KIND, code, &host))
    else {
        return Ok(plain(
            StatusCode::UNAUTHORIZED,
            "sign-in link is invalid or expired",
        ));
    };
    let started_here = cookie(headers, PRELOGIN_COOKIE)
        .map(|nonce| nonce_hash(&nonce))
        .zip(code.body.nh.as_deref())
        .is_some_and(|(have, want)| constant_time_eq(have.as_bytes(), want.as_bytes()));
    if !started_here {
        return Ok(plain(
            StatusCode::UNAUTHORIZED,
            "sign-in did not start in this browser; open the app again",
        ));
    }
    // Kept until the code can no longer verify, leeway included, so it is never accepted
    // twice.
    let expires = chrono::DateTime::from_timestamp(code.exp + TOKEN_LEEWAY_SECS as i64 + 1, 0)
        .unwrap_or_else(Utc::now);
    let first_use = state
        .apps
        .use_token_once(&format!("gateway-code:{}", code.jti), expires, Utc::now())
        .await
        .map_err(app_store_err)?;
    if !first_use {
        return Ok(plain(
            StatusCode::UNAUTHORIZED,
            "sign-in link was already used",
        ));
    }
    let session = sign(
        state,
        SESSION_KIND,
        Duration::hours(SESSION_TTL_HOURS),
        GatewayClaims {
            nh: None,
            ..code.body
        },
    )?;
    let mut response = redirect(rd, "signed in")?;
    set_cookie(
        &mut response,
        &format!(
            "{SESSION_COOKIE}={session}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={}",
            SESSION_TTL_HOURS * 3600
        ),
    )?;
    set_cookie(
        &mut response,
        &format!("{PRELOGIN_COOKIE}=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0"),
    )?;
    Ok(response)
}

/// `GET /_perch/logout` on an app origin: forgets this host's session.
async fn logout_handler() -> Response {
    let mut response = html(
        StatusCode::OK,
        "Signed out",
        "<p>You are signed out of this app.</p>",
    );
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-perch-session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0",
        ),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_stay_on_the_origin() {
        assert_eq!(return_path(Some("/a?b=c")), "/a?b=c");
        assert_eq!(return_path(None), "/");
        for bad in [
            "//evil.example",
            "/\\evil.example",
            "https://evil.example",
            "a",
            "/a\nb",
        ] {
            assert_eq!(return_path(Some(bad)), "/", "{bad}");
        }
    }
}
