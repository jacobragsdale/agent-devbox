use std::time::Duration;

use agent_devbox_protocol::{app_routes, routes};
use agent_devbox_protocol::{
    AccessChangeRequest, AccessChangeResponse, AccessCheckResponse, AccessListResponse,
    AccessScope, AdminAppListResponse, AdminPauseRequest, AppCreateRequest, AppCreateResponse,
    AppHistoryResponse, AppListResponse, AppOpenRequest, AppOpenResponse, AppRestoreRequest,
    AppRestoreResponse, AppStatus, ConfirmationRequired, ConfirmationView, EnvCheckResponse,
    EnvListResponse, EnvShowResponse, Envelope, ErrorCode, HeldListResponse, HeldReleaseRequest,
    PodStopRequest, ReconcileReport, ReleaseCreateRequest, ReleaseListResponse,
    ReleasePromoteRequest, ReleaseView, RollbackRequest, SshCertRequest, SshCertResponse,
    TunnelTicketResponse, WhoamiResponse, WorkspaceDeleteResponse, WorkspaceExtendRequest,
    WorkspaceListResponse, WorkspaceUpRequest, WorkspaceUpResponse, WorkspaceView,
    EDITOR_SESSION_ENV, EDITOR_SESSION_HEADER,
};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{header, Client, Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::config::{parse_base_url, parse_env_id, AuthMode};
use crate::error::{CliError, CliResult};
use crate::ids::{
    is_valid_editor_session_id, validate_app_ref, validate_confirmation_id, validate_workspace_id,
};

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

fn editor_session_header(session: Option<&str>) -> CliResult<Vec<(HeaderName, HeaderValue)>> {
    let Some(id) = session else {
        return Ok(Vec::new());
    };
    if !is_valid_editor_session_id(id) {
        return Err(CliError::new(
            ErrorCode::InvalidInput,
            "invalid writer session ID",
        ));
    }
    let mut value = HeaderValue::from_str(id)
        .map_err(|_| CliError::new(ErrorCode::InvalidInput, "invalid writer session ID"))?;
    value.set_sensitive(true);
    Ok(vec![(
        HeaderName::from_static(EDITOR_SESSION_HEADER),
        value,
    )])
}

/// Fills `{name}` placeholders of a route template. Callers validate every value first, so
/// none contains `/`.
pub(crate) fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (key, value) in values {
        out = out.replace(&format!("{{{key}}}"), value);
    }
    out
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

    pub fn secret_values(&self) -> Vec<&str> {
        self.auth.secret_values()
    }

    fn endpoint(&self, segments: &[&str]) -> CliResult<Url> {
        let mut url = self.base_url.clone();
        url.set_query(None);
        url.set_fragment(None);
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| CliError::new(ErrorCode::InvalidInput, "base URL cannot be a base"))?;
            path.pop_if_empty();
            for seg in segments {
                for part in seg.split('/').filter(|p| !p.is_empty()) {
                    path.push(part);
                }
            }
        }
        Ok(url)
    }

    fn apply_auth(&self, url: Url, method: Method) -> CliResult<RequestBuilder> {
        if url.origin() != self.base_url.origin() {
            return Err(CliError::new(
                ErrorCode::InvalidInput,
                "unexpected API origin",
            ));
        }
        let req = self.http.request(method, url);
        Ok(match &self.auth {
            AuthMode::Bearer(token) => req.bearer_auth(token),
            AuthMode::DevHeader { user, groups } => {
                let req = req.header("X-Dev-User", user);
                if let Some(g) = groups {
                    req.header("X-Dev-Groups", g)
                } else {
                    req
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

    async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<&impl Serialize>,
    ) -> CliResult<T> {
        let url = self.endpoint(segments)?;
        self.send_url(method, url, body, &[]).await
    }

    async fn send_url<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<&impl Serialize>,
        headers: &[(HeaderName, HeaderValue)],
    ) -> CliResult<T> {
        let mut req = self.apply_auth(url, method)?;
        req = req.header(header::ACCEPT, "application/json");
        for (name, value) in headers {
            req = req.header(name.clone(), value.clone());
        }
        if let Some(payload) = body {
            req = req.json(payload);
        }

        let resp = req.send().await.map_err(|e| self.map_reqwest_err(e))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| self.map_reqwest_err(e))?;

        // Try parsing standard Envelope<T> first.
        if let Ok(env) = serde_json::from_str::<Envelope<T>>(&text) {
            return match env {
                Envelope::Ok { data, .. } => Ok(data),
                Envelope::Err { error, .. } => {
                    Err(self.enrich_auth_error(CliError::from_body(error), status))
                }
            };
        }

        if status.is_success() {
            // Fallback in case an endpoint returned raw JSON without an envelope wrapper.
            serde_json::from_str::<T>(&text).map_err(|e| {
                CliError::new(
                    ErrorCode::Internal,
                    format!("unexpected response body from server (HTTP {status}): {e}"),
                )
            })
        } else {
            let code = status_to_error_code(status);
            let sanitized = agent_devbox_protocol::redact_text(&text, &self.secret_values());
            let snippet = if sanitized.trim().is_empty() {
                format!("request failed with HTTP {status}")
            } else {
                format!(
                    "HTTP {status}: {}",
                    sanitized.chars().take(400).collect::<String>()
                )
            };
            Err(self.enrich_auth_error(CliError::new(code, snippet), status))
        }
    }

    fn enrich_auth_error(&self, err: CliError, status: StatusCode) -> CliError {
        if !cfg!(windows)
            && matches!(self.auth, AuthMode::Negotiate)
            && (status == StatusCode::UNAUTHORIZED || err.code == ErrorCode::Unauthorized)
        {
            return CliError::with_hint(
                ErrorCode::SetupRequired,
                "authentication required: SSPI requires Windows",
                "Set AGENT_DEVBOX_TOKEN / AGENT_DEVBOX_DEV_USER.",
            );
        }
        err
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
        let url = self.endpoint(&[routes::HEALTHZ])?;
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
        self.send_json(Method::GET, &[routes::WHOAMI], None::<&()>)
            .await
    }

    pub async fn env_list(&self) -> CliResult<EnvListResponse> {
        self.send_json(Method::GET, &[routes::ENVS], None::<&()>)
            .await
    }

    pub async fn env_show(&self, id: &str) -> CliResult<EnvShowResponse> {
        let (sbu, name) = parse_env_id(id)?;
        self.send_json(Method::GET, &[routes::ENVS, sbu, name], None::<&()>)
            .await
    }

    pub async fn env_check(&self, id: &str) -> CliResult<EnvCheckResponse> {
        let (sbu, name) = parse_env_id(id)?;
        self.send_json(
            Method::GET,
            &[routes::ENVS, sbu, name, "check"],
            None::<&()>,
        )
        .await
    }

    pub async fn ws_upgrade(
        &self,
        key: &str,
    ) -> CliResult<agent_devbox_protocol::WorkspaceUpgradeResponse> {
        self.send_json(
            Method::POST,
            &[routes::WORKSPACES, key, "upgrade"],
            None::<&()>,
        )
        .await
    }

    pub async fn ws_up(&self, req: &WorkspaceUpRequest) -> CliResult<WorkspaceUpResponse> {
        self.send_json(Method::POST, &[routes::WORKSPACES], Some(req))
            .await
    }

    pub async fn ws_list(&self) -> CliResult<WorkspaceListResponse> {
        self.send_json(Method::GET, &[routes::WORKSPACES], None::<&()>)
            .await
    }

    pub async fn ws_show(&self, name_or_id: &str) -> CliResult<WorkspaceView> {
        self.send_json(Method::GET, &[routes::WORKSPACES, name_or_id], None::<&()>)
            .await
    }

    pub async fn ws_extend(
        &self,
        name_or_id: &str,
        minutes: Option<u32>,
    ) -> CliResult<WorkspaceView> {
        let req = WorkspaceExtendRequest { minutes };
        self.send_json(
            Method::POST,
            &[routes::WORKSPACES, name_or_id, "extend"],
            Some(&req),
        )
        .await
    }

    pub async fn ws_stop(&self, name_or_id: &str) -> CliResult<WorkspaceView> {
        self.send_json(
            Method::POST,
            &[routes::WORKSPACES, name_or_id, "stop"],
            None::<&()>,
        )
        .await
    }

    pub async fn ws_rm(&self, name_or_id: &str) -> CliResult<WorkspaceDeleteResponse> {
        self.send_json(
            Method::DELETE,
            &[routes::WORKSPACES, name_or_id],
            None::<&()>,
        )
        .await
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
        let url = self.endpoint(&[routes::WORKSPACES, workspace_id, "ssh-cert"])?;
        let headers = editor_session_header(editor_session)?;
        self.send_url(Method::POST, url, Some(&req), &headers).await
    }

    pub async fn request_tunnel_ticket(
        &self,
        workspace_id: &str,
        editor_session: Option<&str>,
    ) -> CliResult<TunnelTicketResponse> {
        let url = self.endpoint(&[routes::WORKSPACES, workspace_id, "tunnel-ticket"])?;
        let headers = editor_session_header(editor_session)?;
        self.send_url(Method::POST, url, None::<&()>, &headers)
            .await
    }

    // -- Managed applications (builder and administrator routes) ----------------------------

    fn app_url(&self, template: &str, app: &str) -> CliResult<Url> {
        validate_app_ref(app)?;
        self.endpoint(&[&fill(template, &[("app", app)])])
    }

    pub async fn app_create(&self, req: &AppCreateRequest) -> CliResult<AppCreateResponse> {
        self.send_json(Method::POST, &[app_routes::APPS], Some(req))
            .await
    }

    pub async fn app_list(&self, query: Option<&str>) -> CliResult<AppListResponse> {
        let mut url = self.endpoint(&[app_routes::APPS])?;
        if let Some(q) = query.filter(|q| !q.is_empty()) {
            url.query_pairs_mut().append_pair("query", q);
        }
        self.send_url(Method::GET, url, None::<&()>, &[]).await
    }

    pub async fn app_status(&self, app: &str) -> CliResult<AppStatus> {
        let url = self.app_url(app_routes::APP, app)?;
        self.send_url(Method::GET, url, None::<&()>, &[]).await
    }

    pub async fn app_open(&self, app: &str, req: &AppOpenRequest) -> CliResult<AppOpenResponse> {
        let url = self.app_url(app_routes::APP_OPEN, app)?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    /// The protocol names no response type for this route, so the body is passed through.
    pub async fn app_stop(&self, app: &str, req: &PodStopRequest) -> CliResult<Value> {
        let url = self.app_url(app_routes::APP_STOP, app)?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    pub async fn app_history(
        &self,
        app: &str,
        limit: Option<u32>,
    ) -> CliResult<AppHistoryResponse> {
        let mut url = self.app_url(app_routes::APP_HISTORY, app)?;
        if let Some(n) = limit {
            url.query_pairs_mut().append_pair("limit", &n.to_string());
        }
        self.send_url(Method::GET, url, None::<&()>, &[]).await
    }

    pub async fn app_restore(
        &self,
        app: &str,
        req: &AppRestoreRequest,
    ) -> CliResult<AppRestoreResponse> {
        let url = self.app_url(app_routes::APP_RESTORE, app)?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    /// `deploy dev`. The protocol names no response type, so the body is passed through.
    pub async fn release_create(&self, app: &str, req: &ReleaseCreateRequest) -> CliResult<Value> {
        let url = self.app_url(app_routes::APP_RELEASES, app)?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    pub async fn release_list(&self, app: &str) -> CliResult<ReleaseListResponse> {
        let url = self.app_url(app_routes::APP_RELEASES, app)?;
        self.send_url(Method::GET, url, None::<&()>, &[]).await
    }

    pub async fn release_show(&self, app: &str, number: u32) -> CliResult<ReleaseView> {
        validate_app_ref(app)?;
        let path = fill(
            app_routes::APP_RELEASE,
            &[("app", app), ("number", &number.to_string())],
        );
        let url = self.endpoint(&[&path])?;
        self.send_url(Method::GET, url, None::<&()>, &[]).await
    }

    /// Never promotes by itself: the answer names the browser page where the owner confirms.
    pub async fn release_promote(
        &self,
        app: &str,
        number: u32,
        req: &ReleasePromoteRequest,
    ) -> CliResult<ConfirmationRequired> {
        validate_app_ref(app)?;
        let path = fill(
            app_routes::APP_RELEASE_PROMOTE,
            &[("app", app), ("number", &number.to_string())],
        );
        let url = self.endpoint(&[&path])?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    pub async fn release_rollback(
        &self,
        app: &str,
        req: &RollbackRequest,
    ) -> CliResult<ConfirmationRequired> {
        let url = self.app_url(app_routes::APP_ROLLBACK, app)?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    pub async fn access_list(&self, app: &str) -> CliResult<AccessListResponse> {
        let url = self.app_url(app_routes::APP_ACCESS, app)?;
        self.send_url(Method::GET, url, None::<&()>, &[]).await
    }

    pub async fn access_change(
        &self,
        app: &str,
        req: &AccessChangeRequest,
    ) -> CliResult<AccessChangeResponse> {
        let url = self.app_url(app_routes::APP_ACCESS, app)?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    /// The protocol has no request type for this route; the principal and scope go in the
    /// query (`principal`, `target`, and `release` for a review).
    pub async fn access_check(
        &self,
        app: &str,
        principal: &str,
        scope: AccessScope,
    ) -> CliResult<AccessCheckResponse> {
        let mut url = self.app_url(app_routes::APP_ACCESS_CHECK, app)?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("principal", principal);
            match scope {
                AccessScope::Prod => {
                    q.append_pair("target", "prod");
                }
                AccessScope::Review { release } => {
                    q.append_pair("target", "review");
                    q.append_pair("release", &release.to_string());
                }
            }
        }
        self.send_url(Method::GET, url, None::<&()>, &[]).await
    }

    pub async fn confirmation(&self, id: &str) -> CliResult<ConfirmationView> {
        validate_confirmation_id(id)?;
        let url = self.endpoint(&[&fill(app_routes::CONFIRMATION, &[("id", id)])])?;
        self.send_url(Method::GET, url, None::<&()>, &[]).await
    }

    pub async fn admin_apps(&self) -> CliResult<AdminAppListResponse> {
        self.send_json(Method::GET, &[app_routes::ADMIN_APPS], None::<&()>)
            .await
    }

    pub async fn admin_pause(&self, app: &str, req: &AdminPauseRequest) -> CliResult<Value> {
        let url = self.app_url(app_routes::ADMIN_APP_PAUSE, app)?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    pub async fn admin_resume(&self, app: &str) -> CliResult<Value> {
        let url = self.app_url(app_routes::ADMIN_APP_RESUME, app)?;
        self.send_url(Method::POST, url, None::<&()>, &[]).await
    }

    pub async fn admin_held(&self) -> CliResult<HeldListResponse> {
        self.send_json(Method::GET, &[app_routes::ADMIN_HELD], None::<&()>)
            .await
    }

    pub async fn admin_held_release(
        &self,
        workspace_id: &str,
        req: &HeldReleaseRequest,
    ) -> CliResult<Value> {
        validate_workspace_id(workspace_id)?;
        let path = fill(
            app_routes::ADMIN_HELD_RELEASE,
            &[("workspace_id", workspace_id)],
        );
        let url = self.endpoint(&[&path])?;
        self.send_url(Method::POST, url, Some(req), &[]).await
    }

    /// `after_restore` also suspends every grant and invalidates outstanding confirmations.
    pub async fn admin_reconcile(&self, after_restore: bool) -> CliResult<ReconcileReport> {
        let mut url = self.endpoint(&[app_routes::ADMIN_RECONCILE])?;
        if after_restore {
            url.query_pairs_mut().append_pair("after_restore", "true");
        }
        self.send_url(Method::POST, url, None::<&()>, &[]).await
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
fn authentication_is_bound_to_configured_origin() {
    let api = ApiClient::new(
        "https://api.example.com",
        5,
        AuthMode::Bearer("fixture".into()),
    )
    .unwrap();
    assert!(api
        .apply_auth(api.endpoint(&["healthz"]).unwrap(), Method::GET)
        .is_ok());
    for other in [
        "https://other.example.com/",
        "https://api.example.com:8443/",
        "http://api.example.com/",
    ] {
        assert!(api
            .apply_auth(Url::parse(other).unwrap(), Method::GET)
            .is_err());
    }
}
