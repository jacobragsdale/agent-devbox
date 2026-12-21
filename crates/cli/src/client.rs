use std::time::Duration;

use agent_devbox_protocol::{app_routes, routes};
use agent_devbox_protocol::{
    AccessCheckResponse, AccessListResponse, AccessScope, AdminAppListResponse, AppHistoryResponse,
    AppListResponse, AppOpenRequest, AppOpenResponse, AppStatus, ConfirmationView,
    EnvCheckResponse, EnvListResponse, EnvShowResponse, Envelope, ErrorCode, HeldListResponse,
    ReleaseListResponse, ReleaseView, SshCertRequest, SshCertResponse, TunnelTicketResponse,
    WhoamiResponse, WorkspaceListResponse, WorkspaceView, EDITOR_SESSION_ENV,
    EDITOR_SESSION_HEADER,
};
use reqwest::header::HeaderValue;
use reqwest::{header, Client, Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use url::{form_urlencoded, Url};

use crate::config::{parse_base_url, parse_env_id, AuthMode};
use crate::error::{CliError, CliResult};
use crate::ids::{
    is_valid_editor_session_id, validate_app_ref, validate_confirmation_id, validate_workspace_ref,
};

const NO_BODY: Option<&()> = None;

/// Reads the writer session that `ssh-proxy` and `ssh-cert` inherit from the session's SSH child.
pub fn editor_session_from_env() -> CliResult<Option<String>> {
    match std::env::var(EDITOR_SESSION_ENV) {
        Ok(v) if v.trim().is_empty() => Ok(None),
        Ok(v) if is_valid_editor_session_id(v.trim()) => Ok(Some(v.trim().to_string())),
        Ok(_) => Err(CliError::new(
            ErrorCode::InvalidInput,
            format!("{EDITOR_SESSION_ENV} is not a valid writer session ID"),
        )),
        Err(_) => Ok(None),
    }
}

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

pub(crate) fn ws_path(name_or_id: &str, suffix: &str) -> CliResult<String> {
    validate_workspace_ref(name_or_id)?;
    Ok(format!("{}/{name_or_id}{suffix}", routes::WORKSPACES))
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

    pub fn timeout(&self) -> Duration {
        self.timeout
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

    /// Sends one request and unwraps its envelope. `session` is the app writer session.
    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
        session: Option<&str>,
    ) -> CliResult<T> {
        let mut req = self
            .authenticated(method, path)?
            .header(header::ACCEPT, "application/json");
        if let Some(id) = session {
            let mut value = HeaderValue::from_str(id)
                .ok()
                .filter(|_| is_valid_editor_session_id(id))
                .ok_or_else(|| {
                    CliError::new(ErrorCode::InvalidInput, "invalid writer session ID")
                })?;
            value.set_sensitive(true);
            req = req.header(EDITOR_SESSION_HEADER, value);
        }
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
        self.call(Method::GET, path, NO_BODY, None).await
    }

    fn map_reqwest_err(&self, err: reqwest::Error) -> CliError {
        if err.is_timeout() {
            CliError::with_hint(
                ErrorCode::Timeout,
                format!("request timed out after {}s: {err}", self.timeout.as_secs()),
                "Increase --timeout or check control-plane/proxy connectivity.",
            )
        } else if err.is_connect() {
            CliError::with_hint(
                ErrorCode::RuntimeError,
                format!("failed to connect to {}: {err}", self.base_url),
                "Check --url / AGENT_DEVBOX_URL, TLS roots, and HTTP(S)_PROXY settings.",
            )
        } else {
            CliError::new(ErrorCode::RuntimeError, format!("HTTP error: {err}"))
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
            Ok(body.trim().to_string())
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

    pub async fn env_show(&self, id: &str) -> CliResult<EnvShowResponse> {
        parse_env_id(id)?;
        self.get(&format!("{}/{id}", routes::ENVS)).await
    }

    pub async fn env_check(&self, id: &str) -> CliResult<EnvCheckResponse> {
        parse_env_id(id)?;
        self.get(&format!("{}/{id}/check", routes::ENVS)).await
    }

    pub async fn ws_list(&self) -> CliResult<WorkspaceListResponse> {
        self.get(routes::WORKSPACES).await
    }

    pub async fn ws_show(&self, name_or_id: &str) -> CliResult<WorkspaceView> {
        self.get(&ws_path(name_or_id, "")?).await
    }

    /// `editor_session` is the app writer session, required by the server for app workspaces.
    pub async fn request_ssh_cert(
        &self,
        workspace_id: &str,
        public_key: &str,
        editor_session: Option<&str>,
    ) -> CliResult<SshCertResponse> {
        let req = SshCertRequest {
            public_key: public_key.trim().to_string(),
        };
        let path = ws_path(workspace_id, "/ssh-cert")?;
        self.call(Method::POST, &path, Some(&req), editor_session)
            .await
    }

    pub async fn request_tunnel_ticket(
        &self,
        workspace_id: &str,
        editor_session: Option<&str>,
    ) -> CliResult<TunnelTicketResponse> {
        let path = ws_path(workspace_id, "/tunnel-ticket")?;
        self.call(Method::POST, &path, NO_BODY, editor_session)
            .await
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

    pub async fn app_open(&self, app: &str, req: &AppOpenRequest) -> CliResult<AppOpenResponse> {
        let path = app_path(app_routes::APP_OPEN, app)?;
        self.call(Method::POST, &path, Some(req), None).await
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
                    "Save the work, then build it for review (deploy_dev, or `agent-devbox deploy dev`).",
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

    pub async fn admin_held(&self) -> CliResult<HeldListResponse> {
        self.get(app_routes::ADMIN_HELD).await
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
        StatusCode::TOO_MANY_REQUESTS => ErrorCode::QuotaExceeded,
        StatusCode::SERVICE_UNAVAILABLE => ErrorCode::DirectoryUnavailable,
        StatusCode::GATEWAY_TIMEOUT | StatusCode::REQUEST_TIMEOUT => ErrorCode::Timeout,
        _ => ErrorCode::RuntimeError,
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
        assert!(ws_path(bad, "/stop").is_err(), "{bad}");
    }
}
