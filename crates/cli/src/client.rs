use std::time::Duration;

use agent_devbox_protocol::{
    app_routes, routes, AccessCheckResponse, AccessListResponse, AccessScope, AdminAppListResponse,
    AppHistoryResponse, AppListResponse, AppStatus, ConfirmationView, EnvCheckResponse,
    EnvListResponse, Envelope, ErrorCode, PreviewRequest, PreviewScreenshot, PreviewView,
    ReleaseListResponse, ReleaseView, SaveRequest, SaveResponse, SourceSnapshot, WhoamiResponse,
};
use base64::Engine as _;
use reqwest::{header, Client, Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use url::{form_urlencoded, Url};

use crate::config::{parse_base_url, parse_env_id, AuthMode};
use crate::error::{CliError, CliResult};
use crate::ids::{validate_app_ref, validate_confirmation_id};

const NO_BODY: Option<&()> = None;

/// Fills `{name}` placeholders of a route template. Callers validate every value first, so
/// none contains `/`, `?` or a dot segment.
pub(crate) fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (key, value) in values {
        out = out.replace(&format!("{{{key}}}"), value);
    }
    out
}

pub(crate) fn app_path(template: &str, app: &str) -> CliResult<String> {
    validate_app_ref(app)?;
    Ok(fill(template, &[("app", app)]))
}

fn with_query(path: &str, pairs: &[(&str, &str)]) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    format!("{path}?{query}")
}

#[derive(Debug, Clone)]
pub struct ApiClient {
    http: Client,
    base_url: Url,
    auth: AuthMode,
    timeout: Duration,
}

impl ApiClient {
    pub fn new(raw_url: &str, timeout_secs: u64, auth: AuthMode) -> CliResult<Self> {
        let base_url = parse_base_url(raw_url)?;
        let timeout = Duration::from_secs(timeout_secs.max(1));
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .user_agent(concat!("agent-devbox/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| {
                CliError::new(
                    ErrorCode::Internal,
                    format!("failed to initialize HTTP client: {e}"),
                )
            })?;
        Ok(Self {
            http,
            base_url,
            auth,
            timeout,
        })
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub fn timeout_secs(&self) -> u64 {
        self.timeout.as_secs()
    }

    pub fn auth(&self) -> &AuthMode {
        &self.auth
    }

    /// `path` (with an optional query) below the base URL. Credentials only ever go here.
    fn endpoint(&self, path: &str) -> Url {
        let (path, query) = match path.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (path, None),
        };
        let mut url = self.base_url.clone();
        url.set_path(&format!("{}{path}", url.path().trim_end_matches('/')));
        url.set_query(query);
        url.set_fragment(None);
        url
    }

    fn authenticated(&self, method: Method, path: &str) -> CliResult<RequestBuilder> {
        let req = self.http.request(method, self.endpoint(path));
        Ok(match &self.auth {
            AuthMode::DevHeader { user, groups } => {
                let req = req.header("X-Dev-User", user);
                match groups {
                    Some(groups) => req.header("X-Dev-Groups", groups),
                    None => req,
                }
            }
            #[cfg(windows)]
            AuthMode::Negotiate => {
                let host = self
                    .base_url
                    .domain()
                    .filter(|_| self.base_url.scheme() == "https")
                    .ok_or_else(|| {
                        CliError::new(
                            ErrorCode::SetupRequired,
                            "Windows SSO requires an HTTPS API hostname",
                        )
                    })?;
                let token = crate::sspi::negotiate_token(host)
                    .map_err(|e| CliError::new(ErrorCode::Unauthorized, e))?;
                req.header(header::AUTHORIZATION, format!("Negotiate {token}"))
            }
            #[cfg(not(windows))]
            AuthMode::Negotiate => req,
        })
    }

    /// Sends one request and unwraps its envelope.
    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> CliResult<T> {
        let mut req = self
            .authenticated(method, path)?
            .header(header::ACCEPT, "application/json");
        if let Some(payload) = body {
            req = req.json(payload);
        }

        let resp = req.send().await.map_err(|e| self.map_reqwest_err(e))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| self.map_reqwest_err(e))?;
        let err = match serde_json::from_str::<Envelope<T>>(&text) {
            Ok(Envelope::Ok { data, .. }) => return Ok(data),
            Ok(Envelope::Err { error, .. }) => CliError::from_body(error),
            Err(e) if status.is_success() => {
                return Err(CliError::new(
                    ErrorCode::Internal,
                    format!("unexpected response body from server (HTTP {status}): {e}"),
                ))
            }
            // Not from the API: a proxy or a gateway answered.
            Err(_) => {
                let text = agent_devbox_protocol::redact_text(&text, &[]);
                let text: String = text.trim().chars().take(400).collect();
                CliError::new(
                    status_to_error_code(status),
                    format!("request failed with HTTP {status}: {text}"),
                )
            }
        };
        if !cfg!(windows)
            && matches!(self.auth, AuthMode::Negotiate)
            && (status == StatusCode::UNAUTHORIZED || err.code == ErrorCode::Unauthorized)
        {
            return Err(CliError::with_hint(
                ErrorCode::SetupRequired,
                "authentication required: Windows sign-in needs Windows",
                "Against a development server, set AGENT_DEVBOX_DEV_USER.",
            ));
        }
        Err(err)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> CliResult<T> {
        self.call(Method::GET, path, NO_BODY).await
    }

    fn map_reqwest_err(&self, err: reqwest::Error) -> CliError {
        if err.is_timeout() {
            CliError::with_hint(
                ErrorCode::Timeout,
                format!("request timed out after {}s: {err}", self.timeout.as_secs()),
                "Increase --timeout or check control-plane/proxy connectivity.",
            )
        } else if err.is_connect() {
            let cause = cause_of(&err);
            let hint = connect_hint(&cause);
            CliError::with_hint(
                ErrorCode::RuntimeError,
                format!("failed to connect to {}: {cause}", self.base_url),
                hint,
            )
        } else {
            CliError::with_hint(
                ErrorCode::RuntimeError,
                format!(
                    "the connection to {} broke: {}",
                    self.base_url,
                    cause_of(&err)
                ),
                "Run the same command again. What was already saved is not saved twice.",
            )
        }
    }

    pub async fn healthz(&self) -> CliResult<String> {
        let url = self.endpoint(routes::HEALTHZ);
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| self.map_reqwest_err(e))?;
        let status = resp.status();
        let body = resp.text().await.map_err(|e| self.map_reqwest_err(e))?;
        if status.is_success() {
            // A proxy's own page is a success too.
            if matches!(
                serde_json::from_str(&body),
                Ok(Envelope::<serde_json::Value>::Ok { .. })
            ) {
                return Ok("the service answers".into());
            }
            Err(CliError::with_hint(
                ErrorCode::RuntimeError,
                format!("something other than Agent Devbox answers at {}", self.base_url),
                "It may be a sign-in or block page of the proxy. Check AGENT_DEVBOX_URL, and that NO_PROXY names this address if it is an internal one.",
            ))
        } else {
            Err(CliError::new(
                status_to_error_code(status),
                format!("healthz returned HTTP {status}"),
            ))
        }
    }

    pub async fn whoami(&self) -> CliResult<WhoamiResponse> {
        self.get(routes::WHOAMI).await
    }

    pub async fn env_list(&self) -> CliResult<EnvListResponse> {
        self.get(routes::ENVS).await
    }

    pub async fn env_check(&self, id: &str) -> CliResult<EnvCheckResponse> {
        parse_env_id(id)?;
        self.get(&format!("{}/{id}/check", routes::ENVS)).await
    }

    // -- Managed applications. What changes something is in `ops`. --------------------------

    pub async fn app_list(&self, query: Option<&str>) -> CliResult<AppListResponse> {
        match query.filter(|q| !q.is_empty()) {
            Some(q) => {
                self.get(&with_query(app_routes::APPS, &[("query", q)]))
                    .await
            }
            None => self.get(app_routes::APPS).await,
        }
    }

    pub async fn app_status(&self, app: &str) -> CliResult<AppStatus> {
        self.get(&app_path(app_routes::APP, app)?).await
    }

    pub async fn app_history(
        &self,
        app: &str,
        limit: Option<u32>,
    ) -> CliResult<AppHistoryResponse> {
        let path = app_path(app_routes::APP_HISTORY, app)?;
        match limit {
            Some(n) => {
                self.get(&with_query(&path, &[("limit", &n.to_string())]))
                    .await
            }
            None => self.get(&path).await,
        }
    }

    /// What a builder's folder holds of a saved version (default: the newest).
    pub async fn folder_source(
        &self,
        app: &str,
        commit: Option<&str>,
    ) -> CliResult<SourceSnapshot> {
        let path = app_path(app_routes::APP_SOURCE, app)?;
        let mut query = vec![("view", "folder")];
        query.extend(commit.map(|c| ("commit", c)));
        self.get(&with_query(&path, &query)).await
    }

    pub async fn save(&self, app: &str, req: &SaveRequest) -> CliResult<SaveResponse> {
        let path = app_path(app_routes::APP_SAVE, app)?;
        self.call(Method::POST, &path, Some(req)).await
    }

    /// Asks for `commit` to run as the owner's preview.
    pub async fn preview_start(&self, app: &str, commit: &str) -> CliResult<PreviewView> {
        let body = PreviewRequest {
            commit: Some(commit.into()),
        };
        let path = app_path(app_routes::APP_PREVIEW, app)?;
        self.call(Method::POST, &path, Some(&body)).await
    }

    /// The preview now, or once `commit` is finished if that is within `wait` seconds.
    pub async fn preview(
        &self,
        app: &str,
        commit: Option<&str>,
        wait: u64,
    ) -> CliResult<PreviewView> {
        let path = app_path(app_routes::APP_PREVIEW, app)?;
        let wait = wait.to_string();
        let mut query = vec![("wait", wait.as_str())];
        query.extend(commit.map(|c| ("commit", c)));
        self.get(&with_query(&path, &query)).await
    }

    pub async fn preview_screenshot(&self, app: &str) -> CliResult<Vec<u8>> {
        let path = app_path(app_routes::APP_PREVIEW_SCREENSHOT, app)?;
        let shot: PreviewScreenshot = self.get(&path).await?;
        base64::engine::general_purpose::STANDARD
            .decode(shot.png_b64)
            .map_err(|e| CliError::new(ErrorCode::Internal, format!("bad screenshot: {e}")))
    }

    pub async fn release_list(&self, app: &str) -> CliResult<ReleaseListResponse> {
        self.get(&app_path(app_routes::APP_RELEASES, app)?).await
    }

    /// Release `number`, or the newest one.
    pub async fn release(&self, app: &str, number: Option<u32>) -> CliResult<ReleaseView> {
        if let Some(n) = number {
            let path = app_path(app_routes::APP_RELEASE, app)?;
            return self.get(&fill(&path, &[("number", &n.to_string())])).await;
        }
        self.release_list(app)
            .await?
            .releases
            .into_iter()
            .max_by_key(|r| r.number)
            .ok_or_else(|| {
                CliError::with_hint(
                    ErrorCode::NotFound,
                    format!("`{app}` has no releases yet"),
                    format!("Build the saved version for review: agent-devbox deploy dev {app}"),
                )
            })
    }

    pub async fn access_list(&self, app: &str) -> CliResult<AccessListResponse> {
        self.get(&app_path(app_routes::APP_ACCESS, app)?).await
    }

    /// Whether `principal` can open production, or review release `review`.
    pub async fn access_check(
        &self,
        app: &str,
        principal: &str,
        scope: AccessScope,
    ) -> CliResult<AccessCheckResponse> {
        let path = app_path(app_routes::APP_ACCESS_CHECK, app)?;
        let path = match scope {
            AccessScope::Prod => with_query(&path, &[("principal", principal), ("target", "prod")]),
            AccessScope::Review { release } => with_query(
                &path,
                &[
                    ("principal", principal),
                    ("target", "review"),
                    ("release", &release.to_string()),
                ],
            ),
        };
        self.get(&path).await
    }

    pub async fn confirmation(&self, id: &str) -> CliResult<ConfirmationView> {
        validate_confirmation_id(id)?;
        self.get(&fill(app_routes::CONFIRMATION, &[("id", id)]))
            .await
    }

    pub async fn admin_apps(&self) -> CliResult<AdminAppListResponse> {
        self.get(app_routes::ADMIN_APPS).await
    }
}

fn status_to_error_code(status: StatusCode) -> ErrorCode {
    match status {
        StatusCode::BAD_REQUEST => ErrorCode::InvalidInput,
        StatusCode::UNAUTHORIZED => ErrorCode::Unauthorized,
        StatusCode::FORBIDDEN => ErrorCode::AccessDenied,
        StatusCode::NOT_FOUND => ErrorCode::NotFound,
        StatusCode::CONFLICT => ErrorCode::Conflict,
        StatusCode::PRECONDITION_FAILED => ErrorCode::SetupRequired,
        StatusCode::SERVICE_UNAVAILABLE => ErrorCode::DirectoryUnavailable,
        StatusCode::GATEWAY_TIMEOUT | StatusCode::REQUEST_TIMEOUT => ErrorCode::Timeout,
        _ => ErrorCode::RuntimeError,
    }
}

/// What went wrong underneath. The error's own text only says that a request failed.
fn cause_of(err: &dyn std::error::Error) -> String {
    let mut causes = Vec::new();
    let mut next = err.source();
    while let Some(cause) = next {
        causes.push(cause.to_string());
        next = cause.source();
    }
    // The first ones repeat that it failed. The last two say where and why.
    let last = causes.len().saturating_sub(2);
    let text = match causes.get(last..) {
        Some(some) if !some.is_empty() => some.join(": "),
        _ => err.to_string(),
    };
    agent_devbox_protocol::redact_text(&text, &[])
}

/// The next thing to look at. The reader is an agent whose user may not know what a proxy is.
fn connect_hint(cause: &str) -> &'static str {
    let cause = cause.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| cause.contains(w));
    if has(&["certificate", "unknownissuer"]) {
        "This computer does not trust the certificate it was shown. The company's root certificate must be in the system's store. Tell the person to ask IT; trying again does not help."
    } else if has(&["dns", "lookup", "no such host"]) {
        "No such address from here. Is this computer on the company's network or VPN? If it is, check AGENT_DEVBOX_URL."
    } else if has(&["tunnel", "proxy"]) {
        "The proxy did not pass it on. Check HTTPS_PROXY, and that NO_PROXY names this address if it is an internal one."
    } else {
        "Nothing answers there now. Check AGENT_DEVBOX_URL and HTTPS_PROXY with `agent-devbox doctor`, and try again in a minute."
    }
}

#[tokio::test]
async fn a_failed_connection_says_why() {
    let try_at = |url: String| async move {
        let api = ApiClient::new(&url, 5, AuthMode::Negotiate).unwrap();
        api.healthz().await.unwrap_err()
    };
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = gone.local_addr().unwrap().port();
    drop(gone);
    let refused = try_at(format!("http://127.0.0.1:{port}")).await;
    assert!(refused.message.contains("refused"), "{refused:?}");
    assert!(refused.hint.unwrap().starts_with("Nothing answers"));
    // Reserved, so no resolver knows it.
    let unknown = try_at("http://devbox.invalid".into()).await;
    assert!(unknown.hint.unwrap().starts_with("No such address"));
    assert!(connect_hint("invalid peer certificate: UnknownIssuer").contains("root certificate"));
}

#[tokio::test]
async fn a_page_of_the_proxy_is_not_the_service() {
    use axum::{routing::get, Router};
    for (body, ours) in [
        (r#"{"ok":true,"data":{"status":"ok"}}"#, true),
        ("<html>Please sign in</html>", false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(routes::HEALTHZ, get(move || async move { body }));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let api = ApiClient::new(&url, 5, AuthMode::Negotiate).unwrap();
        assert_eq!(api.healthz().await.is_ok(), ours, "{body}");
    }
}

#[test]
fn endpoints_stay_below_the_base_url_and_keep_their_query() {
    let auth = AuthMode::Negotiate;
    let api = ApiClient::new("https://api.example.com/devbox/?x=1#f", 5, auth).unwrap();
    for (path, url) in [
        ("/api/v1/apps", "https://api.example.com/devbox/api/v1/apps"),
        (
            &with_query("/api/v1/apps", &[("query", "a/b?c&d")]),
            "https://api.example.com/devbox/api/v1/apps?query=a%2Fb%3Fc%26d",
        ),
    ] {
        assert_eq!(api.endpoint(path).as_str(), url);
    }
    for bad in ["../whoami", "a?b", "a/b", ""] {
        assert!(app_path(app_routes::APP, bad).is_err(), "{bad}");
    }
}
