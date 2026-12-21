//! Forward authentication for app origins. The gateway proxy asks `authz` about every
//! request; the API answers from PostgreSQL and the directory, never from anything the
//! browser sends except its session cookie.
//!
//! Sign-in starts and ends on the app origin. `/_adb/login` sets a short-lived pre-login
//! cookie and sends the browser to the management site with a `state` that binds the host
//! to that cookie; the management site mints a single-use code for that host and cookie;
//! `/_adb/callback` accepts the code only from the browser holding the cookie. A sign-in
//! link made in one browser therefore cannot sign another browser in, and a session for
//! one host is refused on every other.
//!
//! `authz` never sets a cookie on any status: ingress-nginx copies `Set-Cookie` from a 2xx
//! authorization answer onto the app's response. Cookies are set only on `/_adb/*`.

use agent_devbox_protocol::{app_routes, AccessScope, AppState};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::{Duration, Utc};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::api_routes::ApiState;
use crate::apps::access::decide_view;
use crate::apps::app_store_err;
use crate::apps::store::AppRecord;
use crate::apps::web::{cookie, hmac_sha256, html_escape, normalize_host, random_hex};
use crate::auth::{constant_time_eq, CallerIdentity, DirectoryError};
use crate::error::ApiError;

/// How `authz` answers a request without a valid session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UnauthenticatedMode {
    /// 302 to `/_adb/login` on the app origin for GET and HEAD, 401 otherwise. For proxies
    /// that pass the auth response to the browser (Traefik forwardAuth).
    #[default]
    Redirect,
    /// Always 401. For proxies that accept only 2xx, 401 and 403 from the auth endpoint
    /// and redirect themselves (ingress-nginx `auth-signin`).
    Unauthorized,
}

pub const SESSION_COOKIE: &str = "__Host-adb-session";
pub const PRELOGIN_COOKIE: &str = "__Host-adb-prelogin";
pub const SECRET_HEADER: &str = "x-adb-gateway-secret";
pub const USER_HEADER: &str = "x-adb-user";
const SESSION_KIND: &str = "gateway-session";
const CODE_KIND: &str = "gateway-code";
const STATE_LABEL: &str = "adb-gateway-prelogin";
const SESSION_TTL_HOURS: i64 = 8;
const CODE_TTL_SECS: i64 = 60;
const PRELOGIN_TTL_SECS: i64 = 600;
/// Clock skew accepted on codes and sessions.
const LEEWAY_SECS: u64 = 5;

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
    kind: String,
    sub: String,
    upn: String,
    aud: String,
    iat: i64,
    exp: i64,
    jti: String,
    /// Code only: SHA-256 of the pre-login cookie of the browser that started sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nh: Option<String>,
}

fn sign(
    state: &ApiState,
    kind: &str,
    person: &CallerIdentity,
    host: &str,
    ttl: Duration,
    nonce_hash: Option<String>,
) -> Result<String, ApiError> {
    let now = Utc::now();
    let claims = GatewayClaims {
        kind: kind.into(),
        sub: person.principal_id.clone(),
        upn: person.upn.clone(),
        aud: host.into(),
        iat: now.timestamp(),
        exp: (now + ttl).timestamp(),
        jti: Uuid::new_v4().to_string(),
        nh: nonce_hash,
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(state.jwt_secret.as_bytes()),
    )
    .map_err(|e| ApiError::internal(e.to_string()))
}

/// Valid only for `kind` and exactly `host`.
fn verify(state: &ApiState, kind: &str, token: &str, host: &str) -> Option<GatewayClaims> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.set_audience(&[host]);
    validation.leeway = LEEWAY_SECS;
    let data = decode::<GatewayClaims>(
        token,
        &DecodingKey::from_secret(state.jwt_secret.as_bytes()),
        &validation,
    )
    .ok()?;
    (data.claims.kind == kind && data.claims.aud == host).then_some(data.claims)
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
    pub scope: AccessScope,
}

/// Maps an app origin to its app and scope: a review host exactly, or
/// `<slug>.<prod-domain>`. Anything else is unknown.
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
            scope: AccessScope::Review {
                release: release.number,
            },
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
        scope: AccessScope::Prod,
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

/// `GET /gateway/v1/authz`: 200 with `X-Adb-User` and an empty `Cookie` to allow; 302 or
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
    // 403, never 401: behind ingress-nginx a 401 becomes a sign-in redirect and would hide
    // a misconfigured proxy. The body says nothing about why.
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
        if state.app_settings.gateway_unauthenticated == UnauthenticatedMode::Unauthorized
            || (method != "GET" && method != "HEAD")
        {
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
    let person = match state.directory.lookup_by_principal_id(&session.sub).await {
        Ok(person) => person,
        Err(DirectoryError::NotFound(_)) => return Ok(denied()),
        Err(err) => return Err(err.into()),
    };
    let decision = decide_view(state, &target.app, target.scope, &person, Utc::now()).await?;
    if !decision.allowed {
        return Ok(denied());
    }
    let mut response = plain(StatusCode::OK, "ok");
    let user = HeaderValue::from_str(&person.upn)
        .map_err(|_| ApiError::internal("user name is not a valid header value"))?;
    response.headers_mut().insert(USER_HEADER, user);
    // Empty: the app never sees a browser cookie. ingress-nginx sets the upstream Cookie
    // header from this value; the Traefik chart deletes the header itself.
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

/// Where to go after sign-in on `host`: a path on this origin, or an absolute URL whose
/// host (port dropped, case folded) is `host`, of which only the path and query are kept.
/// ingress-nginx sends the latter, built from the raw `Host` header, so it may carry a port.
/// Anything else is `/`.
fn return_path(rd: Option<&str>, host: &str) -> String {
    let Some(rd) = rd.map(str::trim).filter(|rd| !rd.is_empty()) else {
        return "/".into();
    };
    if rd.starts_with('/') {
        return safe_relative(rd).unwrap_or("/").to_string();
    }
    let Ok(url) = url::Url::parse(rd) else {
        return "/".into();
    };
    let same_host = matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().and_then(normalize_host).as_deref() == Some(host);
    if !same_host {
        return "/".into();
    }
    let mut path = url.path().to_string();
    if let Some(q) = url.query() {
        path.push('?');
        path.push_str(q);
    }
    safe_relative(&path).unwrap_or("/").to_string()
}

#[derive(Debug, Default, Deserialize)]
struct AppLoginQuery {
    #[serde(default)]
    rd: Option<String>,
}

/// `GET /_adb/login` on an app origin: sets the pre-login cookie and sends the browser to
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
    let path = return_path(rd, &host);
    let nonce = random_hex(32);
    let nh = nonce_hash(&nonce);
    let exp = Utc::now().timestamp() + PRELOGIN_TTL_SECS;
    let location = format!(
        "{}{}?host={}&rd={}&state={}",
        state.app_settings.portal_url,
        app_routes::GATEWAY_LOGIN,
        url_encode(&host),
        url_encode(&path),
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
    let path = return_path(query.rd.as_deref(), &host);
    let code = sign(
        state,
        CODE_KIND,
        caller,
        &host,
        Duration::seconds(CODE_TTL_SECS),
        Some(nh),
    )?;
    redirect(
        &format!(
            "https://{host}{}?code={}&rd={}",
            app_routes::GATEWAY_CALLBACK,
            url_encode(&code),
            url_encode(&path)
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

/// `GET /_adb/callback` on an app origin: trades a code for this host's session cookie.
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
    let rd = query.rd.as_deref().and_then(safe_relative).unwrap_or("/");
    let Some(claims) = query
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
        .zip(claims.nh.as_deref())
        .is_some_and(|(have, want)| constant_time_eq(have.as_bytes(), want.as_bytes()));
    if !started_here {
        return Ok(plain(
            StatusCode::UNAUTHORIZED,
            "sign-in did not start in this browser; open the app again",
        ));
    }
    // Kept until the code can no longer verify, leeway included, so it is never accepted
    // twice.
    let expires = chrono::DateTime::from_timestamp(claims.exp + LEEWAY_SECS as i64 + 1, 0)
        .unwrap_or_else(Utc::now);
    let first_use = state
        .apps
        .use_token_once(&format!("gateway-code:{}", claims.jti), expires, Utc::now())
        .await
        .map_err(app_store_err)?;
    if !first_use {
        return Ok(plain(
            StatusCode::UNAUTHORIZED,
            "sign-in link was already used",
        ));
    }
    let person = CallerIdentity {
        principal_id: claims.sub,
        upn: claims.upn,
        display_name: String::new(),
        directory: state.app_settings.audience_directory,
        enabled: true,
        groups: Vec::new(),
    };
    let session = sign(
        state,
        SESSION_KIND,
        &person,
        &host,
        Duration::hours(SESSION_TTL_HOURS),
        None,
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

/// `GET /_adb/logout` on an app origin: forgets this host's session.
async fn logout_handler() -> Response {
    let mut response = html(
        StatusCode::OK,
        "Signed out",
        "<p>You are signed out of this app.</p>",
    );
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-adb-session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0",
        ),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_stay_on_the_origin() {
        assert_eq!(safe_relative("/a?b=c"), Some("/a?b=c"));
        for bad in [
            "//evil.example",
            "/\\evil.example",
            "https://evil.example",
            "a",
            "/a\nb",
        ] {
            assert_eq!(safe_relative(bad), None, "{bad}");
        }
    }

    #[test]
    fn return_paths_keep_only_this_host() {
        let host = "notes.apps.example.com";
        for (rd, want) in [
            (None, "/"),
            (Some("/a?b=c"), "/a?b=c"),
            (Some("//evil.example/x"), "/"),
            (Some("https://notes.apps.example.com/x?y=1"), "/x?y=1"),
            // ingress-nginx: scheme://<raw Host><escaped URI>, so a port and any case.
            (Some("https://Notes.Apps.Example.com:443/x%20y"), "/x%20y"),
            (Some("http://notes.apps.example.com:8443/"), "/"),
            (Some("https://other.apps.example.com/x"), "/"),
            (Some("https://user@notes.apps.example.com/x"), "/"),
            (Some("javascript:alert(1)"), "/"),
            (Some("notes.apps.example.com/x"), "/"),
        ] {
            assert_eq!(return_path(rd, host), want, "{rd:?}");
        }
    }
}
