//! [`SourceHost`] on GitHub (github.com or a GHE.com data-residency host) over REST.
//!
//! Two GitHub Apps. The *provisioning* App creates repositories, turns Actions off on
//! them, writes custom properties and dispatches the one platform workflow. The *content*
//! App reads and writes Git data and has no Workflows permission, so GitHub itself
//! refuses a workflow file. Every content token and every per-repository provisioning
//! token is narrowed to one repository; only two provisioning calls (create a repository,
//! search the organization by custom property) use an organization-wide token, and each
//! gets its own with only the permissions that call needs.
//!
//! Commits never change, so a commit's tree listing is cached per `(repository, commit)`:
//! reading a whole commit costs the commit, its tree and one call per blob.
//!
//! Every repository call uses `/repositories/{id}/...`, so a rename cannot redirect a
//! write. Tokens and keys never appear in an error or a log line.
//!
//! PORT: verify — `/repositories/{id}/...` is GitHub's ID-addressed alias of
//! `/repos/{owner}/{repo}/...`. It is long-standing but not in the REST reference;
//! confirm every route used here answers on it at the work API host.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_devbox_protocol::{is_valid_project_path, stamps, DRAFT_BRANCH, RELEASED_BRANCH};
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::GitHubConfig;
use crate::host::*;
use crate::local::{require_app_id, require_release_id};
use crate::objects::{
    commit_id, file_mode, git_blob_id, is_object_id, require_branch, require_object_id,
    require_signature, tree_id, truncate,
};
use crate::tree_cache::{self, Tree, TreeCache, MAX_CACHED_TREE_ENTRIES};

const API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = "agent-devbox";

/// Branch holding the one commit GitHub needs before its Git Data API works on a new
/// repository (it answers 409 on an empty one). Never `draft` or `main`.
pub const INIT_BRANCH: &str = "adb-init";
const INIT_PATH: &str = ".adb-init";
pub const INIT_MESSAGE: &str = "agent-devbox: initialize repository";
// PORT: an address the organization accepts as a commit identity.
const INIT_EMAIL: &str = "agent-devbox@example.com";
const INIT_DATE: &str = "2000-01-01T00:00:00Z";

/// The platform workflow sets `run-name: adb-release <release_id>`.
pub const RUN_TITLE_PREFIX: &str = "adb-release ";
const RUN_PAGE_SIZE: usize = 50;
// PORT: tune. How many pages of recent runs `find_build` scans before deciding a release
// has no run. Too few would let `dispatch_build` start a second build for an old release.
const RUN_PAGES: u32 = 6;
/// A run can take several seconds to appear after a dispatch. Within this window the same
/// process does not dispatch the same release again.
const DISPATCH_MEMO: Duration = Duration::from_secs(15 * 60);
/// The same after a dispatch GitHub did not answer, which may or may not have started one.
const UNANSWERED_DISPATCH_MEMO: Duration = Duration::from_secs(2 * 60);
const TOKEN_REFRESH_MARGIN_MINUTES: i64 = 5;

type Perms = &'static [(&'static str, &'static str)];

// PORT: verify — key names are from "Create an installation access token for an app"
// (REST 2022-11-28) and the endpoint table in "Permissions required for GitHub Apps".
// `POST /orgs/{org}/repos` also lists a "Repository creation" permission that the token
// request has no key for; if creation answers 403 at work, that is the first suspect.
const CONTENT_READ: Perms = &[("contents", "read")];
const CONTENT_WRITE: Perms = &[("contents", "write")];
/// Organization-wide, for `POST /orgs/{org}/repos` only. Creation stamps the custom
/// properties in the same request.
const ORG_CREATE: Perms = &[
    ("administration", "write"),
    ("organization_custom_properties", "read"),
    ("repository_custom_properties", "write"),
];
/// Organization-wide, for `GET /orgs/{org}/properties/values` only.
// PORT: verify — that the property search needs nothing beyond this read permission.
const ORG_SEARCH: Perms = &[("organization_custom_properties", "read")];
/// One repository by name, read-only: the lookup that learns a repository's ID.
// PORT: verify — that `metadata: read` alone answers `GET /repos/{owner}/{repo}` and
// `GET /repositories/{id}/properties/values` on a private repository.
const REPO_META_READ: Perms = &[("metadata", "read")];
const REPO_ADMIN_READ: Perms = &[("administration", "read")];
const REPO_ADMIN_WRITE: Perms = &[
    ("administration", "write"),
    ("repository_custom_properties", "write"),
];
const PIPELINE_READ: Perms = &[("actions", "read")];
const PIPELINE_WRITE: Perms = &[("actions", "write")];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum App {
    Provisioning,
    Content,
}

impl App {
    fn label(self) -> &'static str {
        match self {
            Self::Provisioning => "provisioning",
            Self::Content => "content",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Scope {
    /// Every repository the organization installation covers. Only for creating a
    /// repository and for the organization-wide property search.
    Org,
    /// One repository, by ID.
    Repo(u64),
    /// One repository of the organization, by name, before its ID is known.
    RepoNamed(String),
    /// The platform repository, by name, through its own installation.
    Pipeline,
}

struct AppKey {
    app_id: String,
    key: EncodingKey,
}

struct CachedToken {
    token: String,
    refresh_at: DateTime<Utc>,
}

struct Dispatched {
    at: Instant,
    answered: bool,
}

struct Inner {
    api: String,
    org: String,
    pipeline_repo: String,
    pipeline_name: String,
    workflow: String,
    pipeline_ref: String,
    http: reqwest::Client,
    provisioning: AppKey,
    content: AppKey,
    installations: Mutex<HashMap<(App, bool), u64>>,
    tokens: Mutex<HashMap<(App, Scope, Perms), CachedToken>>,
    dispatched: Mutex<HashMap<String, Dispatched>>,
    trees: TreeCache,
}

/// GitHub-backed [`SourceHost`]. Clones share caches.
#[derive(Clone)]
pub struct GitHubHost {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for GitHubHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubHost")
            .field("api", &self.inner.api)
            .field("org", &self.inner.org)
            .field("pipeline_repo", &self.inner.pipeline_repo)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn load_key(app: App, app_id: &str, path: &std::path::Path) -> Result<AppKey, SourceError> {
    if app_id.is_empty() || !app_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(SourceError::Invalid(format!(
            "the {} app ID must be the numeric App ID or the client ID",
            app.label()
        )));
    }
    let pem = std::fs::read(path).map_err(|e| {
        SourceError::Invalid(format!(
            "cannot read the {} app key at {}: {}",
            app.label(),
            path.display(),
            e.kind()
        ))
    })?;
    let key = EncodingKey::from_rsa_pem(&pem).map_err(|_| {
        SourceError::Invalid(format!(
            "the {} app key at {} is not an RSA private key in PEM form",
            app.label(),
            path.display()
        ))
    })?;
    let key = AppKey {
        app_id: app_id.to_string(),
        key,
    };
    // Sign once now so a bad key fails at startup, not at the first save.
    sign_app_jwt(app, &key)?;
    Ok(key)
}

fn sign_app_jwt(app: App, key: &AppKey) -> Result<String, SourceError> {
    #[derive(Serialize)]
    struct Claims<'a> {
        iat: i64,
        exp: i64,
        iss: &'a str,
    }
    let now = Utc::now().timestamp();
    // Backdated a minute for clock drift; GitHub refuses an expiry over ten minutes out.
    let claims = Claims {
        iat: now - 60,
        exp: now + 9 * 60,
        iss: &key.app_id,
    };
    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key.key)
        .map_err(|_| SourceError::Invalid(format!("the {} app key cannot sign a JWT", app.label())))
}

fn check_api_url(raw: &str) -> Result<String, SourceError> {
    let url = url::Url::parse(raw)
        .map_err(|_| SourceError::Invalid(format!("`{}` is not a URL", truncate(raw, 120))))?;
    let loopback = matches!(
        url.host_str(),
        Some("127.0.0.1") | Some("localhost") | Some("[::1]")
    );
    match url.scheme() {
        "https" => {}
        // Plain HTTP would put installation tokens on the wire; only a local fake gets it.
        "http" if loopback => {}
        _ => {
            return Err(SourceError::Invalid(
                "the GitHub API URL must use https".into(),
            ))
        }
    }
    Ok(raw.trim_end_matches('/').to_string())
}

/// One HTTP exchange. The body is kept only for parsing; it is never logged.
struct Reply {
    status: StatusCode,
    rate_limited: bool,
    body: Vec<u8>,
}

impl Reply {
    fn ok(&self) -> bool {
        self.status.is_success()
    }

    fn code(&self) -> u16 {
        self.status.as_u16()
    }

    fn json<T: DeserializeOwned>(&self, what: &str) -> Result<T, SourceError> {
        serde_json::from_slice(&self.body).map_err(|e| {
            SourceError::Unavailable(format!(
                "{what}: unexpected response (line {}, column {})",
                e.line(),
                e.column()
            ))
        })
    }

    /// GitHub's `message` and any `errors[].message`/`code`, cleaned and bounded.
    fn message(&self) -> String {
        let Ok(value) = serde_json::from_slice::<Value>(&self.body) else {
            return String::new();
        };
        let mut parts = Vec::new();
        if let Some(m) = value.get("message").and_then(Value::as_str) {
            parts.push(m.to_string());
        }
        if let Some(errors) = value.get("errors").and_then(Value::as_array) {
            for e in errors {
                if let Some(m) = e.get("message").and_then(Value::as_str) {
                    parts.push(m.to_string());
                } else if let Some(c) = e.get("code").and_then(Value::as_str) {
                    parts.push(c.to_string());
                }
            }
        }
        truncate(&parts.join("; "), 300)
    }

    fn error(&self, what: &str) -> SourceError {
        classify(self.code(), self.rate_limited, &self.message(), what)
    }
}

/// Maps a GitHub failure onto [`SourceError`].
pub(crate) fn classify(status: u16, rate_limited: bool, message: &str, what: &str) -> SourceError {
    let detail = if message.is_empty() {
        format!("{what}: HTTP {status}")
    } else {
        format!("{what}: HTTP {status}: {message}")
    };
    let lower = message.to_ascii_lowercase();
    match status {
        404 => SourceError::NotFound(detail),
        429 => SourceError::Unavailable(detail),
        403 if rate_limited || lower.contains("rate limit") => SourceError::Unavailable(detail),
        401 | 403 | 422 => SourceError::Denied(detail),
        // Git Data answers 409 while a repository is empty or still being created.
        409 => SourceError::Unavailable(detail),
        s if s >= 500 => SourceError::Unavailable(detail),
        _ => SourceError::Invalid(detail),
    }
}

fn query(pairs: &[(&str, &str)]) -> String {
    let mut s = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

#[derive(Deserialize)]
struct GhRepo {
    id: u64,
    full_name: String,
    private: bool,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct PropValue {
    property_name: String,
    value: Value,
}

fn props_map(list: Vec<PropValue>) -> BTreeMap<String, String> {
    list.into_iter()
        .filter_map(|p| {
            let value = match p.value {
                Value::String(s) => s,
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
                _ => return None,
            };
            Some((p.property_name, value))
        })
        .collect()
}

#[derive(Deserialize)]
struct OrgPropItem {
    repository_id: u64,
    properties: Vec<PropValue>,
}

#[derive(Deserialize)]
struct ShaRef {
    sha: String,
}

#[derive(Deserialize)]
struct GhIdent {
    name: String,
    email: String,
    date: DateTime<Utc>,
}

#[derive(Deserialize)]
struct GhCommit {
    tree: ShaRef,
    #[serde(default)]
    parents: Vec<ShaRef>,
    message: String,
}

#[derive(Deserialize)]
struct GhTreeEntry {
    path: String,
    mode: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Deserialize)]
struct GhTree {
    tree: Vec<GhTreeEntry>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
struct ListedCommitBody {
    message: String,
    author: GhIdent,
}

#[derive(Deserialize)]
struct ListedCommit {
    sha: String,
    commit: ListedCommitBody,
    #[serde(default)]
    parents: Vec<ShaRef>,
}

#[derive(Deserialize)]
struct GhRun {
    id: u64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    display_title: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    run_attempt: Option<u32>,
    head_sha: String,
    html_url: String,
    created_at: DateTime<Utc>,
    /// Workflow file the run came from, such as `.github/workflows/app-release.yml`.
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    head_branch: Option<String>,
    #[serde(default)]
    event: Option<String>,
}

#[derive(Deserialize)]
struct GhRuns {
    workflow_runs: Vec<GhRun>,
}

fn run_state(status: Option<&str>, conclusion: Option<&str>) -> BuildRunState {
    match status {
        Some("completed") => match conclusion {
            Some("success") => BuildRunState::Succeeded,
            _ => BuildRunState::Failed,
        },
        Some("in_progress") => BuildRunState::Running,
        // queued, requested, waiting, pending, action_required, or absent.
        _ => BuildRunState::Queued,
    }
}

enum Created {
    Repo(u64),
    NameTaken,
}

impl GitHubHost {
    /// Loads both App keys and builds an HTTP client that honours `HTTPS_PROXY`.
    pub fn new(config: GitHubConfig) -> Result<Self, SourceError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| SourceError::Invalid(format!("building the HTTP client: {e}")))?;
        Self::with_client(config, http)
    }

    /// As [`GitHubHost::new`] with a caller-built client (custom roots, no proxy in tests).
    pub fn with_client(config: GitHubConfig, http: reqwest::Client) -> Result<Self, SourceError> {
        let api = check_api_url(&config.api_url)?;
        if !is_name(&config.org) {
            return Err(SourceError::Invalid(
                "the organization name is not valid".into(),
            ));
        }
        let Some((owner, name)) = config.pipeline_repo.split_once('/') else {
            return Err(SourceError::Invalid(
                "the pipeline repository must be `owner/name`".into(),
            ));
        };
        if !is_name(owner) || !is_name(name) {
            return Err(SourceError::Invalid(
                "the pipeline repository must be `owner/name`".into(),
            ));
        }
        if !is_name(&config.pipeline_workflow) {
            return Err(SourceError::Invalid(
                "the pipeline workflow must be a workflow file name".into(),
            ));
        }
        require_branch(&config.pipeline_ref)?;
        let provisioning = load_key(
            App::Provisioning,
            &config.provisioning_app_id,
            &config.provisioning_key_path,
        )?;
        let content = load_key(
            App::Content,
            &config.content_app_id,
            &config.content_key_path,
        )?;
        Ok(Self {
            inner: Arc::new(Inner {
                api,
                org: config.org.clone(),
                pipeline_name: name.to_string(),
                pipeline_repo: config.pipeline_repo.clone(),
                workflow: config.pipeline_workflow.clone(),
                pipeline_ref: config.pipeline_ref.clone(),
                http,
                provisioning,
                content,
                installations: Mutex::new(HashMap::new()),
                tokens: Mutex::new(HashMap::new()),
                dispatched: Mutex::new(HashMap::new()),
                trees: TreeCache::new(MAX_CACHED_TREE_ENTRIES),
            }),
        })
    }

    fn app_key(&self, app: App) -> &AppKey {
        match app {
            App::Provisioning => &self.inner.provisioning,
            App::Content => &self.inner.content,
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        body: Option<&Value>,
    ) -> Result<Reply, SourceError> {
        let route = path.split('?').next().unwrap_or(path);
        let mut req = self
            .inner
            .http
            .request(method.clone(), format!("{}{path}", self.inner.api))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .bearer_auth(bearer);
        if let Some(body) = body {
            req = req.json(body);
        }
        let unavailable = |e: reqwest::Error| {
            let kind = if e.is_timeout() {
                "timed out"
            } else if e.is_connect() {
                "could not connect"
            } else {
                "request failed"
            };
            SourceError::Unavailable(format!("{method} {route}: {kind}"))
        };
        let resp = req.send().await.map_err(unavailable)?;
        let status = resp.status();
        let headers = resp.headers();
        let rate_limited = headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            == Some("0")
            || headers.contains_key(reqwest::header::RETRY_AFTER);
        let body = resp.bytes().await.map_err(unavailable)?.to_vec();
        Ok(Reply {
            status,
            rate_limited,
            body,
        })
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        body: Option<&Value>,
    ) -> Result<Reply, SourceError> {
        let what = format!("{method} {}", path.split('?').next().unwrap_or(path));
        let reply = self.send(method, path, bearer, body).await?;
        if reply.ok() {
            Ok(reply)
        } else {
            Err(reply.error(&what))
        }
    }

    async fn installation(&self, app: App, pipeline: bool) -> Result<u64, SourceError> {
        if let Some(id) = lock(&self.inner.installations).get(&(app, pipeline)) {
            return Ok(*id);
        }
        // PORT: verify — both lookups take the App JWT.
        let path = if pipeline {
            format!("/repos/{}/installation", self.inner.pipeline_repo)
        } else {
            format!("/orgs/{}/installation", self.inner.org)
        };
        let jwt = sign_app_jwt(app, self.app_key(app))?;
        let reply = self.send(Method::GET, &path, &jwt, None).await?;
        if reply.code() == 404 {
            return Err(SourceError::Denied(format!(
                "the {} app is not installed on {}",
                app.label(),
                if pipeline {
                    &self.inner.pipeline_repo
                } else {
                    &self.inner.org
                }
            )));
        }
        if !reply.ok() {
            return Err(reply.error(&format!("GET {path}")));
        }
        #[derive(Deserialize)]
        struct Installation {
            id: u64,
        }
        let id = reply.json::<Installation>(&format!("GET {path}"))?.id;
        lock(&self.inner.installations).insert((app, pipeline), id);
        Ok(id)
    }

    /// An installation token for exactly `scope` and `perms`, cached until five minutes
    /// before it expires.
    async fn token(&self, app: App, scope: Scope, perms: Perms) -> Result<String, SourceError> {
        let key = (app, scope.clone(), perms);
        if let Some(cached) = lock(&self.inner.tokens).get(&key) {
            if Utc::now() < cached.refresh_at {
                return Ok(cached.token.clone());
            }
        }
        let pipeline = scope == Scope::Pipeline;
        let installation = self.installation(app, pipeline).await?;
        let permissions: serde_json::Map<String, Value> = perms
            .iter()
            .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
            .collect();
        let mut body = json!({ "permissions": permissions });
        match &scope {
            Scope::Org => {}
            Scope::Repo(id) => body["repository_ids"] = json!([id]),
            Scope::RepoNamed(name) => body["repositories"] = json!([name]),
            Scope::Pipeline => body["repositories"] = json!([self.inner.pipeline_name]),
        }
        let path = format!("/app/installations/{installation}/access_tokens");
        let jwt = sign_app_jwt(app, self.app_key(app))?;
        let reply = self.send(Method::POST, &path, &jwt, Some(&body)).await?;
        if !reply.ok() {
            if matches!(reply.code(), 401 | 404) {
                lock(&self.inner.installations).remove(&(app, pipeline));
            }
            let message = reply.message();
            // PORT: verify — GitHub answers 422 when a requested repository is not in
            // the installation, which for an ID means it does not exist (or was moved out).
            if reply.code() == 422 && message.to_ascii_lowercase().contains("repositor") {
                match &scope {
                    Scope::Repo(id) => {
                        return Err(SourceError::NotFound(format!("repository {id}")))
                    }
                    Scope::RepoNamed(name) => {
                        return Err(SourceError::NotFound(format!("repository {name}")))
                    }
                    Scope::Org | Scope::Pipeline => {}
                }
            }
            return Err(classify(
                reply.code(),
                reply.rate_limited,
                &message,
                &format!("minting a {} app token", app.label()),
            ));
        }
        #[derive(Deserialize)]
        struct Minted {
            token: String,
            expires_at: DateTime<Utc>,
        }
        // The body holds the token: never let it reach an error message.
        let minted: Minted = serde_json::from_slice(&reply.body).map_err(|_| {
            SourceError::Unavailable(format!(
                "minting a {} app token: unexpected response",
                app.label()
            ))
        })?;
        let refresh_at =
            minted.expires_at - chrono::Duration::minutes(TOKEN_REFRESH_MARGIN_MINUTES);
        lock(&self.inner.tokens).insert(
            key,
            CachedToken {
                token: minted.token.clone(),
                refresh_at,
            },
        );
        Ok(minted.token)
    }

    async fn repo_properties(
        &self,
        token: &str,
        repo_id: u64,
    ) -> Result<BTreeMap<String, String>, SourceError> {
        let reply = self
            .call(
                Method::GET,
                &format!("/repositories/{repo_id}/properties/values"),
                token,
                None,
            )
            .await?;
        Ok(props_map(reply.json("custom properties")?))
    }

    async fn load_repo(&self, token: &str, repo_id: u64) -> Result<Option<RepoRef>, SourceError> {
        let reply = self
            .send(
                Method::GET,
                &format!("/repositories/{repo_id}"),
                token,
                None,
            )
            .await?;
        if reply.code() == 404 {
            return Ok(None);
        }
        if !reply.ok() {
            return Err(reply.error(&format!("GET /repositories/{repo_id}")));
        }
        let repo: GhRepo = reply.json("repository")?;
        #[derive(Deserialize)]
        struct ActionsPermissions {
            enabled: bool,
        }
        let actions: ActionsPermissions = self
            .call(
                Method::GET,
                &format!("/repositories/{repo_id}/actions/permissions"),
                token,
                None,
            )
            .await?
            .json("actions permissions")?;
        let properties = self.repo_properties(token, repo_id).await?;
        // An `internal` repository reports `private: true` but is visible enterprise-wide.
        let private = repo.private && repo.visibility.as_deref().is_none_or(|v| v == "private");
        Ok(Some(RepoRef {
            id: repo.id,
            full_name: repo.full_name,
            private,
            actions_enabled: actions.enabled,
            properties,
        }))
    }

    /// The one repository whose own `adb-app-id` property equals `app_id`.
    async fn find_stamped(&self, token: &str, app_id: &str) -> Result<Option<u64>, SourceError> {
        // PORT: verify — `props.<name>:<value>` qualifier syntax of `repository_query`.
        let q = format!("props.{}:{app_id}", stamps::REPO_APP_ID);
        let path = format!(
            "/orgs/{}/properties/values?{}",
            self.inner.org,
            query(&[("repository_query", &q), ("per_page", "100")])
        );
        let items: Vec<OrgPropItem> = self
            .call(Method::GET, &path, token, None)
            .await?
            .json("organization properties")?;
        // The query narrows the list; the exact property value decides.
        let ids: Vec<u64> = items
            .into_iter()
            .filter(|item| {
                item.properties.iter().any(|p| {
                    p.property_name == stamps::REPO_APP_ID && p.value.as_str() == Some(app_id)
                })
            })
            .map(|item| item.repository_id)
            .collect();
        match ids.as_slice() {
            [] => Ok(None),
            [id] => Ok(Some(*id)),
            many => Err(SourceError::Denied(format!(
                "{} repositories are stamped with app {app_id}; an administrator must resolve it",
                many.len()
            ))),
        }
    }

    async fn create_repo(&self, token: &str, req: &ProvisionRepo) -> Result<Created, SourceError> {
        let body = json!({
            "name": format!("app-{}", req.app_id),
            "description": truncate(&req.description, 300),
            "private": true,
            "visibility": "private",
            "auto_init": false,
            "has_issues": false,
            "has_wiki": false,
            "has_projects": false,
            // Stamped at creation so no crash can leave an unstamped repository behind.
            // The PATCH in provision_repo covers a host that ignores this field.
            "custom_properties": req.stamps(),
        });
        let path = format!("/orgs/{}/repos", self.inner.org);
        let reply = self.send(Method::POST, &path, token, Some(&body)).await?;
        if reply.ok() {
            #[derive(Deserialize)]
            struct Id {
                id: u64,
            }
            return Ok(Created::Repo(reply.json::<Id>("created repository")?.id));
        }
        if reply.code() == 422
            && reply
                .message()
                .to_ascii_lowercase()
                .contains("already exists")
        {
            return Ok(Created::NameTaken);
        }
        Err(reply.error(&format!("POST {path}")))
    }

    async fn get_ref(
        &self,
        token: &str,
        repo_id: u64,
        branch: &str,
    ) -> Result<Option<String>, SourceError> {
        let path = format!("/repositories/{repo_id}/git/ref/heads/{branch}");
        let reply = self.send(Method::GET, &path, token, None).await?;
        // 409: the repository is empty, so no branch exists.
        if matches!(reply.code(), 404 | 409) {
            return Ok(None);
        }
        if !reply.ok() {
            return Err(reply.error(&format!("GET {path}")));
        }
        #[derive(Deserialize)]
        struct GhRef {
            object: ShaRef,
        }
        Ok(Some(reply.json::<GhRef>("ref")?.object.sha))
    }

    async fn get_commit(
        &self,
        token: &str,
        repo_id: u64,
        sha: &str,
    ) -> Result<Option<GhCommit>, SourceError> {
        let path = format!("/repositories/{repo_id}/git/commits/{sha}");
        let reply = self.send(Method::GET, &path, token, None).await?;
        if matches!(reply.code(), 404 | 409 | 422) {
            return Ok(None);
        }
        if !reply.ok() {
            return Err(reply.error(&format!("GET {path}")));
        }
        reply.json("commit").map(Some)
    }

    async fn tree_entries(
        &self,
        token: &str,
        repo_id: u64,
        tree: &str,
    ) -> Result<Vec<GhTreeEntry>, SourceError> {
        let path = format!("/repositories/{repo_id}/git/trees/{tree}?recursive=1");
        let tree: GhTree = self
            .call(Method::GET, &path, token, None)
            .await?
            .json("tree")?;
        if tree.truncated {
            // Saves hold at most a few hundred files; GitHub truncates at 100,000 entries.
            return Err(SourceError::Invalid(format!(
                "tree {} is too large to read in one request",
                truncate(&path, 120)
            )));
        }
        Ok(tree.tree)
    }

    /// Makes a new, empty repository usable by the Git Data API, which answers 409 until
    /// the repository holds one commit. The commit lives on [`INIT_BRANCH`] so `draft`
    /// and `main` still start absent. Safe to repeat and to resume after a crash.
    async fn ensure_initialized(&self, repo_id: u64) -> Result<(), SourceError> {
        let token = self
            .token(App::Content, Scope::Repo(repo_id), CONTENT_WRITE)
            .await?;
        let mut init = self.get_ref(&token, repo_id, INIT_BRANCH).await?;
        if init.is_none() {
            let main = self.get_ref(&token, repo_id, RELEASED_BRANCH).await?;
            let draft = self.get_ref(&token, repo_id, DRAFT_BRANCH).await?;
            if main.is_none() && draft.is_none() {
                init = self.bootstrap(&token, repo_id).await?;
            } else {
                // Resume: GitHub may have put the bootstrap commit on the default branch.
                for sha in [main, draft].into_iter().flatten() {
                    if let Some(c) = self.get_commit(&token, repo_id, &sha).await? {
                        if c.parents.is_empty() && c.message == INIT_MESSAGE {
                            init = Some(sha);
                            break;
                        }
                    }
                }
            }
            let Some(sha) = &init else {
                return Ok(());
            };
            if self.get_ref(&token, repo_id, INIT_BRANCH).await?.is_none() {
                let body = json!({ "ref": format!("refs/heads/{INIT_BRANCH}"), "sha": sha });
                let path = format!("/repositories/{repo_id}/git/refs");
                let reply = self.send(Method::POST, &path, &token, Some(&body)).await?;
                if !reply.ok() && reply.code() != 422 {
                    return Err(reply.error(&format!("POST {path}")));
                }
            }
        }
        let Some(init) = init else {
            return Ok(());
        };
        for branch in [RELEASED_BRANCH, DRAFT_BRANCH] {
            if self.get_ref(&token, repo_id, branch).await?.as_deref() != Some(init.as_str()) {
                continue;
            }
            let admin = self
                .token(App::Provisioning, Scope::Repo(repo_id), REPO_ADMIN_WRITE)
                .await?;
            let repo: GhRepo = self
                .call(
                    Method::GET,
                    &format!("/repositories/{repo_id}"),
                    &admin,
                    None,
                )
                .await?
                .json("repository")?;
            if repo.default_branch.as_deref() == Some(branch) {
                self.call(
                    Method::PATCH,
                    &format!("/repositories/{repo_id}"),
                    &admin,
                    Some(&json!({ "default_branch": INIT_BRANCH })),
                )
                .await?;
            }
            let path = format!("/repositories/{repo_id}/git/refs/heads/{branch}");
            let reply = self.send(Method::DELETE, &path, &token, None).await?;
            if !reply.ok() && reply.code() != 422 {
                return Err(reply.error(&format!("DELETE {path}")));
            }
        }
        Ok(())
    }

    /// Writes the bootstrap commit with the Contents API, the one write GitHub accepts on
    /// an empty repository. `None` when the repository turns out to hold commits already.
    async fn bootstrap(&self, token: &str, repo_id: u64) -> Result<Option<String>, SourceError> {
        let branches = self
            .send(
                Method::GET,
                &format!("/repositories/{repo_id}/branches?per_page=1"),
                token,
                None,
            )
            .await?;
        if branches.ok() && !branches.json::<Vec<Value>>("branches")?.is_empty() {
            return Ok(None);
        }
        let ident = json!({ "name": "agent-devbox", "email": INIT_EMAIL, "date": INIT_DATE });
        let mut body = json!({
            "message": INIT_MESSAGE,
            "content": B64.encode(b"agent-devbox\n"),
            "author": ident,
            "committer": ident,
            "branch": INIT_BRANCH,
        });
        let path = format!("/repositories/{repo_id}/contents/{INIT_PATH}");
        let mut reply = self.send(Method::PUT, &path, token, Some(&body)).await?;
        if matches!(reply.code(), 404 | 422) {
            // PORT: verify — whether an empty repository accepts `branch`. Without it the
            // commit lands on the default branch, which ensure_initialized then clears.
            if let Some(map) = body.as_object_mut() {
                map.remove("branch");
            }
            reply = self.send(Method::PUT, &path, token, Some(&body)).await?;
        }
        if !reply.ok() {
            return Err(reply.error(&format!("PUT {path}")));
        }
        #[derive(Deserialize)]
        struct Written {
            commit: ShaRef,
        }
        Ok(Some(reply.json::<Written>("bootstrap commit")?.commit.sha))
    }

    async fn upload_blob(
        &self,
        token: &str,
        repo_id: u64,
        content: &[u8],
        expected: &str,
    ) -> Result<(), SourceError> {
        let path = format!("/repositories/{repo_id}/git/blobs");
        let body = json!({ "content": B64.encode(content), "encoding": "base64" });
        let mut reply = self.send(Method::POST, &path, token, Some(&body)).await?;
        if reply.code() == 409 {
            self.ensure_initialized(repo_id).await?;
            reply = self.send(Method::POST, &path, token, Some(&body)).await?;
        }
        if !reply.ok() {
            return Err(reply.error(&format!("POST {path}")));
        }
        let got = reply.json::<ShaRef>("blob")?.sha;
        if got != expected {
            return Err(SourceError::Unavailable(format!(
                "GitHub stored a blob as {got}, expected {expected}"
            )));
        }
        Ok(())
    }

    async fn create_commit_inner(
        &self,
        repo_id: u64,
        spec: &CommitSpec,
    ) -> Result<String, SourceError> {
        require_signature(&spec.author)?;
        if let Some(parent) = &spec.parent {
            require_object_id(parent, "parent commit")?;
        }
        let token = self
            .token(App::Content, Scope::Repo(repo_id), CONTENT_WRITE)
            .await?;

        let files = match &spec.tree {
            TreeSource::Files(files) => {
                for f in files {
                    if !is_valid_project_path(&f.path) {
                        return Err(SourceError::Invalid(format!(
                            "`{}` is not a plain relative project path",
                            truncate(&f.path, 120)
                        )));
                    }
                }
                Some(
                    files
                        .iter()
                        .map(|f| (f, git_blob_id(&f.content)))
                        .collect::<Vec<_>>(),
                )
            }
            TreeSource::CopyOf(_) => None,
        };
        let tree = match (&spec.tree, &files) {
            (_, Some(files)) => tree_id(
                files
                    .iter()
                    .map(|(f, id)| (f.path.as_str(), f.executable, id.as_str())),
            )?,
            (TreeSource::CopyOf(source), None) => {
                require_object_id(source, "commit")?;
                self.get_commit(&token, repo_id, source)
                    .await?
                    .ok_or_else(|| SourceError::NotFound(format!("commit {source}")))?
                    .tree
                    .sha
            }
            (TreeSource::Files(_), None) => unreachable!("files are always collected"),
        };

        // A retry finds its commit already stored and uploads nothing.
        let timestamp = spec.timestamp.timestamp();
        let expected = commit_id(
            &tree,
            spec.parent.as_deref(),
            &spec.author,
            timestamp,
            &spec.message,
        );
        if self.get_commit(&token, repo_id, &expected).await?.is_some() {
            return Ok(expected);
        }

        let mut known: HashSet<String> = HashSet::new();
        if let Some(parent) = &spec.parent {
            let missing = || SourceError::NotFound(format!("parent commit {parent}"));
            if files.is_some() {
                // Usually cached: the save just read the parent to keep refused paths.
                known = match self.tree_of(&token, repo_id, parent).await {
                    Ok(tree) => tree.iter().map(|e| e.blob_id.clone()).collect(),
                    Err(SourceError::NotFound(_)) => return Err(missing()),
                    Err(e) => return Err(e),
                };
            } else if self.get_commit(&token, repo_id, parent).await?.is_none() {
                return Err(missing());
            }
        }

        let tree_sha = match files {
            Some(files) => {
                for (file, id) in &files {
                    if known.insert(id.clone()) {
                        self.upload_blob(&token, repo_id, &file.content, id).await?;
                    }
                }
                // Full entries and no `base_tree`, so a path absent from the save is deleted.
                // PORT: verify — nested `a/b/c` paths in one create-tree call.
                let entries: Vec<Value> = files
                    .iter()
                    .map(|(f, id)| {
                        json!({
                            "path": f.path,
                            "mode": file_mode(f.executable),
                            "type": "blob",
                            "sha": id,
                        })
                    })
                    .collect();
                let created: ShaRef = self
                    .call(
                        Method::POST,
                        &format!("/repositories/{repo_id}/git/trees"),
                        &token,
                        Some(&json!({ "tree": entries })),
                    )
                    .await?
                    .json("tree")?;
                if created.sha != tree {
                    tracing::debug!(repo_id, "GitHub computed a different tree ID than expected");
                }
                created.sha
            }
            None => tree,
        };

        let date = DateTime::from_timestamp(timestamp, 0)
            .unwrap_or(spec.timestamp)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let ident = json!({ "name": spec.author.name, "email": spec.author.email, "date": date });
        // Explicit author and committer: the ID depends only on the spec, and GitHub
        // does not sign a commit whose committer is given.
        let body = json!({
            "message": spec.message,
            "tree": tree_sha,
            "parents": spec.parent.iter().collect::<Vec<_>>(),
            "author": ident,
            "committer": ident,
        });
        let created: ShaRef = self
            .call(
                Method::POST,
                &format!("/repositories/{repo_id}/git/commits"),
                &token,
                Some(&body),
            )
            .await?
            .json("commit")?;
        if created.sha != expected {
            tracing::debug!(
                repo_id,
                "GitHub computed a different commit ID than expected"
            );
        }
        Ok(created.sha)
    }

    async fn advance_inner(
        &self,
        repo_id: u64,
        branch: &str,
        expected_old: Option<&str>,
        new: &str,
    ) -> Result<RefAdvance, SourceError> {
        require_branch(branch)?;
        require_object_id(new, "commit")?;
        if let Some(old) = expected_old {
            require_object_id(old, "expected commit")?;
        }
        let token = self
            .token(App::Content, Scope::Repo(repo_id), CONTENT_WRITE)
            .await?;
        let actual = self.get_ref(&token, repo_id, branch).await?;
        if actual.as_deref() == Some(new) {
            return Ok(RefAdvance::AlreadyAt);
        }
        if actual.as_deref() != expected_old {
            return Ok(RefAdvance::Conflict { actual });
        }
        // GitHub has no compare-and-swap on refs. Creation fails if the ref exists and an
        // update with `force: false` fails unless it is a fast-forward, which together
        // refuse any move away from a head someone else just wrote.
        let (method, path, body) = match expected_old {
            None => (
                Method::POST,
                format!("/repositories/{repo_id}/git/refs"),
                json!({ "ref": format!("refs/heads/{branch}"), "sha": new }),
            ),
            Some(_) => (
                Method::PATCH,
                format!("/repositories/{repo_id}/git/refs/heads/{branch}"),
                json!({ "sha": new, "force": false }),
            ),
        };
        let reply = self
            .send(method.clone(), &path, &token, Some(&body))
            .await?;
        if reply.ok() {
            return Ok(RefAdvance::Advanced);
        }
        if !matches!(reply.code(), 409 | 422) {
            return Err(reply.error(&format!("{method} {path}")));
        }
        let actual = self.get_ref(&token, repo_id, branch).await?;
        if actual.as_deref() == Some(new) {
            return Ok(RefAdvance::AlreadyAt);
        }
        if actual.as_deref() != expected_old {
            return Ok(RefAdvance::Conflict { actual });
        }
        if self.get_commit(&token, repo_id, new).await?.is_none() {
            return Err(SourceError::NotFound(format!("commit {new}")));
        }
        // A 422 is also how a repository rule refuses a push.
        if reply
            .message()
            .to_ascii_lowercase()
            .contains("fast forward")
        {
            return Ok(RefAdvance::NotFastForward);
        }
        Err(reply.error(&format!("{method} {path}")))
    }

    /// The regular files of `commit`, sorted by path: from the cache, or with two calls
    /// (the commit, then its recursive tree) that fill it.
    async fn tree_of(&self, token: &str, repo_id: u64, commit: &str) -> Result<Tree, SourceError> {
        require_object_id(commit, "commit")?;
        if let Some(tree) = self.inner.trees.get(repo_id, commit) {
            return Ok(tree);
        }
        let c = self
            .get_commit(token, repo_id, commit)
            .await?
            .ok_or_else(|| SourceError::NotFound(format!("commit {commit}")))?;
        let mut entries = Vec::new();
        for e in self.tree_entries(token, repo_id, &c.tree.sha).await? {
            if e.kind != "blob" || (e.mode != "100644" && e.mode != "100755") {
                continue;
            }
            // The ID goes into a URL path when the file is read.
            if !is_object_id(&e.sha) {
                return Err(SourceError::Unavailable(format!(
                    "tree of commit {commit}: an entry has no usable blob ID"
                )));
            }
            entries.push(TreeEntry {
                executable: e.mode == "100755",
                path: e.path,
                blob_id: e.sha,
                size: e.size.unwrap_or(0),
            });
        }
        let tree = tree_cache::sorted(entries);
        self.inner.trees.insert(repo_id, commit, tree.clone());
        Ok(tree)
    }

    /// Whether a run is the configured workflow file, dispatched on the pipeline ref. The
    /// list is already filtered by workflow, event and branch; this check does not rely
    /// on that, so a copy of the workflow dispatched from another branch with the same
    /// run name is never taken for the platform's run.
    fn is_pipeline_run(&self, run: &GhRun) -> bool {
        let file = format!(".github/workflows/{}", self.inner.workflow);
        let reference = self.inner.pipeline_ref.as_str();
        // PORT: verify — the run's `path` at work. Some runs report the file with an
        // `@ref` suffix; only a suffix naming the pipeline ref is accepted.
        let path_ok = run.path.as_deref().is_some_and(|p| {
            p == file
                || p.strip_prefix(file.as_str())
                    .and_then(|rest| rest.strip_prefix('@'))
                    .is_some_and(|r| {
                        r == reference || r.strip_prefix("refs/heads/") == Some(reference)
                    })
        });
        // PORT: verify — `head_branch` of a run dispatched on a tag is the tag name.
        path_ok
            && run.event.as_deref() == Some("workflow_dispatch")
            && run.head_branch.as_deref() == Some(reference)
    }

    /// After creation found the name `app-<app_id>` taken. The property search can lag a
    /// creation, so look at that repository itself, with a read-only token narrowed to
    /// it by name, and adopt it only if it carries this app ID.
    async fn adopt_by_name(&self, req: &ProvisionRepo) -> Result<u64, SourceError> {
        let name = format!("app-{}", req.app_id);
        let token = self
            .token(
                App::Provisioning,
                Scope::RepoNamed(name.clone()),
                REPO_META_READ,
            )
            .await?;
        let path = format!("/repos/{}/{name}", self.inner.org);
        let repo: GhRepo = self
            .call(Method::GET, &path, &token, None)
            .await?
            .json("repository")?;
        let props = self.repo_properties(&token, repo.id).await?;
        if props.get(stamps::REPO_APP_ID) != Some(&req.app_id) {
            return Err(SourceError::Denied(format!(
                "a repository named {name} already exists and is not stamped with app {}",
                req.app_id
            )));
        }
        Ok(repo.id)
    }

    /// Claims the one dispatch of a release. `false`: it was already dispatched.
    fn claim_dispatch(&self, release_id: &str) -> Result<bool, SourceError> {
        let mut memo = lock(&self.inner.dispatched);
        memo.retain(|_, d| {
            let window = if d.answered {
                DISPATCH_MEMO
            } else {
                UNANSWERED_DISPATCH_MEMO
            };
            d.at.elapsed() < window
        });
        match memo.get(release_id) {
            Some(d) if d.answered => Ok(false),
            Some(_) => Err(SourceError::Unavailable(
                "an earlier dispatch has not been answered; waiting for its run".into(),
            )),
            None => {
                memo.insert(
                    release_id.to_string(),
                    Dispatched {
                        at: Instant::now(),
                        answered: false,
                    },
                );
                Ok(true)
            }
        }
    }
}

#[async_trait]
impl SourceHost for GitHubHost {
    fn kind(&self) -> &'static str {
        "github"
    }

    async fn provision_repo(&self, req: &ProvisionRepo) -> Result<RepoRef, SourceError> {
        require_app_id(&req.app_id)?;
        let search = self
            .token(App::Provisioning, Scope::Org, ORG_SEARCH)
            .await?;
        let found = self.find_stamped(&search, &req.app_id).await?;
        let repo_id = match found {
            Some(id) => id,
            None => {
                let create = self
                    .token(App::Provisioning, Scope::Org, ORG_CREATE)
                    .await?;
                match self.create_repo(&create, req).await? {
                    Created::Repo(id) => id,
                    Created::NameTaken => self.adopt_by_name(req).await?,
                }
            }
        };

        let admin = self
            .token(App::Provisioning, Scope::Repo(repo_id), REPO_ADMIN_WRITE)
            .await?;
        self.call(
            Method::PUT,
            &format!("/repositories/{repo_id}/actions/permissions"),
            &admin,
            Some(&json!({ "enabled": false })),
        )
        .await?;
        let props = self.repo_properties(&admin, repo_id).await?;
        let missing: Vec<Value> = req
            .stamps()
            .into_iter()
            .filter(|(name, _)| !props.contains_key(name))
            .map(|(name, value)| json!({ "property_name": name, "value": value }))
            .collect();
        if !missing.is_empty() {
            self.call(
                Method::PATCH,
                &format!("/repositories/{repo_id}/properties/values"),
                &admin,
                Some(&json!({ "properties": missing })),
            )
            .await?;
        }
        self.ensure_initialized(repo_id).await?;

        let repo = self
            .load_repo(&admin, repo_id)
            .await?
            .ok_or_else(|| SourceError::NotFound(format!("repository {repo_id}")))?;
        if repo.properties.get(stamps::REPO_APP_ID) != Some(&req.app_id) {
            return Err(SourceError::Denied(format!(
                "repository {repo_id} is not stamped with app {}",
                req.app_id
            )));
        }
        if !repo.private {
            return Err(SourceError::Denied(format!(
                "repository {} is not private",
                repo.full_name
            )));
        }
        if repo.actions_enabled {
            return Err(SourceError::Denied(format!(
                "GitHub Actions is still enabled on {}",
                repo.full_name
            )));
        }
        Ok(repo)
    }

    async fn get_repo(&self, repo_id: u64) -> Result<Option<RepoRef>, SourceError> {
        let token = match self
            .token(App::Provisioning, Scope::Repo(repo_id), REPO_ADMIN_READ)
            .await
        {
            Ok(t) => t,
            Err(SourceError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        self.load_repo(&token, repo_id).await
    }

    async fn list_app_repos(&self) -> Result<Vec<RepoRef>, SourceError> {
        let token = self
            .token(App::Provisioning, Scope::Org, ORG_SEARCH)
            .await?;
        let mut ids = Vec::new();
        for page in 1.. {
            let path = format!(
                "/orgs/{}/properties/values?{}",
                self.inner.org,
                query(&[("per_page", "100"), ("page", &page.to_string())])
            );
            let items: Vec<OrgPropItem> = self
                .call(Method::GET, &path, &token, None)
                .await?
                .json("organization properties")?;
            let count = items.len();
            for item in items {
                let props = props_map(item.properties);
                if props
                    .get(stamps::REPO_APP_ID)
                    .is_some_and(|v| !v.is_empty())
                {
                    ids.push(item.repository_id);
                }
            }
            if count < 100 {
                break;
            }
        }
        ids.sort_unstable();
        ids.dedup();
        // Each repository is read with its own read-only token, never the org-wide one.
        let mut repos = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(repo) = self.get_repo(id).await? {
                repos.push(repo);
            }
        }
        Ok(repos)
    }

    async fn read_ref(&self, repo_id: u64, branch: &str) -> Result<Option<String>, SourceError> {
        require_branch(branch)?;
        let token = self
            .token(App::Content, Scope::Repo(repo_id), CONTENT_READ)
            .await?;
        self.get_ref(&token, repo_id, branch).await
    }

    async fn create_commit(&self, repo_id: u64, spec: &CommitSpec) -> Result<String, SourceError> {
        self.create_commit_inner(repo_id, spec).await
    }

    async fn advance_ref(
        &self,
        repo_id: u64,
        branch: &str,
        expected_old: Option<&str>,
        new: &str,
    ) -> Result<RefAdvance, SourceError> {
        self.advance_inner(repo_id, branch, expected_old, new).await
    }

    async fn read_tree(&self, repo_id: u64, commit: &str) -> Result<Vec<TreeEntry>, SourceError> {
        let token = self
            .token(App::Content, Scope::Repo(repo_id), CONTENT_READ)
            .await?;
        Ok(self.tree_of(&token, repo_id, commit).await?.to_vec())
    }

    async fn read_file(
        &self,
        repo_id: u64,
        commit: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, SourceError> {
        if !is_valid_project_path(path) {
            return Err(SourceError::Invalid(format!(
                "`{}` is not a plain relative project path",
                truncate(path, 120)
            )));
        }
        let token = self
            .token(App::Content, Scope::Repo(repo_id), CONTENT_READ)
            .await?;
        // One call per file once the commit's tree is cached.
        let tree = self.tree_of(&token, repo_id, commit).await?;
        let Some(blob_id) = tree_cache::find(&tree, path).map(|e| e.blob_id.clone()) else {
            return Ok(None);
        };
        #[derive(Deserialize)]
        struct Blob {
            content: String,
            #[serde(default)]
            encoding: Option<String>,
        }
        let blob: Blob = self
            .call(
                Method::GET,
                &format!("/repositories/{repo_id}/git/blobs/{blob_id}"),
                &token,
                None,
            )
            .await?
            .json("blob")?;
        let bytes = match blob.encoding.as_deref() {
            Some("utf-8") => blob.content.into_bytes(),
            _ => {
                let compact: String = blob
                    .content
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                B64.decode(compact)
                    .map_err(|_| SourceError::Unavailable("blob content is not base64".into()))?
            }
        };
        if git_blob_id(&bytes) != blob_id {
            return Err(SourceError::Unavailable(format!(
                "blob {blob_id} came back with different content"
            )));
        }
        Ok(Some(bytes))
    }

    async fn list_commits(
        &self,
        repo_id: u64,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<CommitInfo>, SourceError> {
        require_branch(branch)?;
        let token = self
            .token(App::Content, Scope::Repo(repo_id), CONTENT_READ)
            .await?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(head) = self.get_ref(&token, repo_id, branch).await? else {
            return Ok(Vec::new());
        };
        // GitHub lists every reachable commit; walking first parents through the pages
        // gives the trait's order even if history ever holds a merge.
        let per_page = limit.clamp(1, 100);
        let mut seen: HashMap<String, ListedCommit> = HashMap::new();
        let mut out = Vec::new();
        let mut cursor = Some(head.clone());
        let mut page = 1u32;
        let mut exhausted = false;
        while let Some(id) = cursor.clone() {
            if out.len() >= limit {
                break;
            }
            if let Some(c) = seen.remove(&id) {
                cursor = c.parents.first().map(|p| p.sha.clone());
                out.push(CommitInfo {
                    id: c.sha,
                    parent: cursor.clone(),
                    message: c.commit.message,
                    author: Signature {
                        name: c.commit.author.name,
                        email: c.commit.author.email,
                    },
                    timestamp: c.commit.author.date,
                });
                continue;
            }
            if exhausted {
                break;
            }
            let path = format!(
                "/repositories/{repo_id}/commits?{}",
                query(&[
                    ("sha", &head),
                    ("per_page", &per_page.to_string()),
                    ("page", &page.to_string()),
                ])
            );
            page += 1;
            let items: Vec<ListedCommit> = self
                .call(Method::GET, &path, &token, None)
                .await?
                .json("commits")?;
            exhausted = items.len() < per_page;
            for item in items {
                seen.insert(item.sha.clone(), item);
            }
        }
        Ok(out)
    }

    async fn dispatch_build(&self, req: &BuildDispatch) -> Result<(), SourceError> {
        require_release_id(&req.release_id)?;
        require_app_id(&req.app_id)?;
        require_object_id(&req.source_commit, "source commit")?;
        if self.find_build(&req.release_id).await?.is_some() {
            return Ok(());
        }
        let token = self
            .token(App::Provisioning, Scope::Pipeline, PIPELINE_WRITE)
            .await?;
        if !self.claim_dispatch(&req.release_id)? {
            return Ok(());
        }
        let body = json!({
            "ref": self.inner.pipeline_ref,
            "inputs": {
                "release_id": req.release_id,
                "app_id": req.app_id,
                "repo_id": req.repo_id.to_string(),
                "source_commit": req.source_commit,
                "template_version": req.template_version,
            },
        });
        let path = format!(
            "/repos/{}/actions/workflows/{}/dispatches",
            self.inner.pipeline_repo, self.inner.workflow
        );
        // No answer keeps the claim: the run may have started.
        let reply = self.send(Method::POST, &path, &token, Some(&body)).await?;
        let mut memo = lock(&self.inner.dispatched);
        if !reply.ok() {
            memo.remove(&req.release_id);
            return Err(reply.error(&format!("POST {path}")));
        }
        if let Some(claim) = memo.get_mut(&req.release_id) {
            claim.answered = true;
        }
        Ok(())
    }

    async fn find_build(&self, release_id: &str) -> Result<Option<BuildRun>, SourceError> {
        require_release_id(release_id)?;
        let token = self
            .token(App::Provisioning, Scope::Pipeline, PIPELINE_READ)
            .await?;
        let title = format!("{RUN_TITLE_PREFIX}{release_id}");
        let mut best: Option<GhRun> = None;
        for page in 1..=RUN_PAGES {
            // Runs of the configured workflow file, dispatched on the pipeline ref only.
            let path = format!(
                "/repos/{}/actions/workflows/{}/runs?{}",
                self.inner.pipeline_repo,
                self.inner.workflow,
                query(&[
                    ("event", "workflow_dispatch"),
                    ("branch", &self.inner.pipeline_ref),
                    ("per_page", &RUN_PAGE_SIZE.to_string()),
                    ("page", &page.to_string()),
                ])
            );
            let runs: GhRuns = self
                .call(Method::GET, &path, &token, None)
                .await?
                .json("workflow runs")?;
            let count = runs.workflow_runs.len();
            for run in runs.workflow_runs {
                let titled = run.display_title.as_deref() == Some(title.as_str())
                    || run.name.as_deref() == Some(title.as_str());
                let matches = titled && self.is_pipeline_run(&run);
                let newer = best
                    .as_ref()
                    .is_none_or(|b| (run.created_at, run.id) > (b.created_at, b.id));
                if matches && newer {
                    best = Some(run);
                }
            }
            // Runs come newest first, so the first page with a match holds the newest.
            if best.is_some() || count < RUN_PAGE_SIZE {
                break;
            }
        }
        Ok(best.map(|run| BuildRun {
            release_id: release_id.to_string(),
            run_id: run.id,
            run_attempt: run.run_attempt.unwrap_or(1),
            state: run_state(run.status.as_deref(), run.conclusion.as_deref()),
            artifact_name: format!("image-{release_id}"),
            pipeline_commit: run.head_sha,
            url: run.html_url,
            message: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github_fake::{self, Fake, TestKeys, CONTENT_APP, PIPELINE_NAME, PROVISIONING_APP};
    use chrono::TimeZone;

    async fn setup() -> Option<(GitHubHost, Fake, TestKeys)> {
        let Some(keys) = github_fake::generate_keys() else {
            eprintln!("skipping: openssl is not on PATH");
            return None;
        };
        let fake = github_fake::start(&keys).await;
        let host = github_fake::host(&fake, &keys);
        Some((host, fake, keys))
    }

    fn provision(app_id: &str) -> ProvisionRepo {
        ProvisionRepo {
            app_id: app_id.into(),
            slug: "milestones".into(),
            env_id: "general-dev".into(),
            description: "Milestone tracker".into(),
        }
    }

    fn spec(parent: Option<&str>, files: &[(&str, &str)]) -> CommitSpec {
        CommitSpec {
            parent: parent.map(str::to_string),
            tree: TreeSource::Files(
                files
                    .iter()
                    .map(|(path, body)| CommitFile {
                        path: (*path).into(),
                        executable: false,
                        content: body.as_bytes().to_vec(),
                    })
                    .collect(),
            ),
            author: Signature {
                name: "Bob".into(),
                email: "bob@contoso.com".into(),
            },
            timestamp: Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap(),
            message: "save".into(),
        }
    }

    fn perms_json(perms: Perms) -> Value {
        Value::Object(
            perms
                .iter()
                .map(|(k, v)| ((*k).to_string(), json!(v)))
                .collect(),
        )
    }

    /// Every token request names minimal permissions and, for content, one repository.
    /// An organization-wide token only creates a repository or searches by property.
    fn assert_tokens_are_narrow(fake: &Fake) {
        let requests = fake.with(|s| s.token_requests.clone());
        assert!(!requests.is_empty());
        let mut seen = HashSet::new();
        for r in &requests {
            let perms = r.body["permissions"]
                .as_object()
                .expect("permissions are always named");
            assert!(!perms.contains_key("workflows"), "{:?}", r.body);
            assert!(
                seen.insert((r.app_id.clone(), r.body.to_string())),
                "token minted twice instead of cached: {:?}",
                r.body
            );
            let ids = r.body["repository_ids"].as_array();
            if r.app_id == CONTENT_APP {
                assert_eq!(
                    ids.map(Vec::len),
                    Some(1),
                    "content token not narrowed: {:?}",
                    r.body
                );
                assert!(r.body.get("repositories").is_none());
                assert_eq!(perms.keys().collect::<Vec<_>>(), vec!["contents"]);
                continue;
            }
            assert_eq!(r.app_id, PROVISIONING_APP);
            let perms = &r.body["permissions"];
            match (ids, r.body["repositories"].as_array()) {
                (Some(ids), None) => {
                    assert_eq!(ids.len(), 1);
                    assert!(
                        [perms_json(REPO_ADMIN_READ), perms_json(REPO_ADMIN_WRITE)].contains(perms),
                        "{perms}"
                    );
                }
                (None, Some(names)) if names == &vec![json!(PIPELINE_NAME)] => {
                    assert!(
                        [perms_json(PIPELINE_READ), perms_json(PIPELINE_WRITE)].contains(perms),
                        "{perms}"
                    );
                }
                (None, Some(names)) => {
                    // The by-name lookup after a creation found the name taken: read-only.
                    assert_eq!(names.len(), 1);
                    assert!(names[0].as_str().is_some_and(|n| n.starts_with("app-")));
                    assert_eq!(perms, &perms_json(REPO_META_READ));
                }
                (None, None) => {
                    assert!(
                        [perms_json(ORG_SEARCH), perms_json(ORG_CREATE)].contains(perms),
                        "{perms}"
                    );
                }
                other => panic!("unexpected narrowing {other:?}"),
            }
        }
        let org = format!("/orgs/{}", github_fake::ORG);
        for call in fake.with(|s| s.org_wide_calls.clone()) {
            assert!(
                call == format!("GET {org}/properties/values")
                    || call == format!("POST {org}/repos"),
                "an organization-wide token was used for {call}"
            );
        }
    }

    #[tokio::test]
    async fn conforms_with_narrow_cached_tokens() {
        let Some((host, fake, _keys)) = setup().await else {
            return;
        };
        crate::conformance::run(&host).await;
        assert_tokens_are_narrow(&fake);
    }

    #[tokio::test]
    async fn provisioning_turns_actions_off_stamps_and_initializes() {
        let Some((host, fake, _keys)) = setup().await else {
            return;
        };
        fake.with(|s| s.ignore_create_properties = true);
        let repo = host
            .provision_repo(&provision("gh0000000001"))
            .await
            .unwrap();
        assert!(repo.private && !repo.actions_enabled);
        assert_eq!(repo.full_name, "contoso-apps/app-gh0000000001");
        fake.with(|s| {
            let r = &s.repos[&repo.id];
            assert!(!r.actions_enabled);
            assert_eq!(r.props[stamps::REPO_APP_ID], "gh0000000001");
            assert_eq!(r.props[stamps::REPO_SLUG], "milestones");
            // Only the bootstrap branch exists; draft and main start absent.
            assert_eq!(r.refs.keys().collect::<Vec<_>>(), vec![INIT_BRANCH]);
            assert_eq!(r.default_branch.as_deref(), Some(INIT_BRANCH));
        });
        assert_eq!(host.read_ref(repo.id, "draft").await.unwrap(), None);
        assert_eq!(host.read_ref(repo.id, "main").await.unwrap(), None);

        // A stamped repository the search index has not caught up with is still found,
        // through a read-only token narrowed to that repository by name.
        fake.with(|s| s.lag_property_search = true);
        let again = host
            .provision_repo(&provision("gh0000000001"))
            .await
            .unwrap();
        assert_eq!(again.id, repo.id);
        assert!(fake.with(|s| s
            .token_requests
            .iter()
            .any(|r| r.body["repositories"] == json!(["app-gh0000000001"]))));
        assert_tokens_are_narrow(&fake);
    }

    #[tokio::test]
    async fn reading_a_commit_costs_one_call_per_file() {
        let Some((host, fake, keys)) = setup().await else {
            return;
        };
        let repo = host
            .provision_repo(&provision("gh0000000006"))
            .await
            .unwrap();
        let paths: Vec<String> = (0..24)
            .map(|i| format!("src/part{}/file{i}.ts", i % 4))
            .collect();
        let files: Vec<(&str, &str)> = paths.iter().map(|p| (p.as_str(), p.as_str())).collect();
        let commit = host
            .create_commit(repo.id, &spec(None, &files))
            .await
            .unwrap();
        let n = files.len();
        let calls = || fake.with(|s| s.calls.len());

        // A second host on the same server has no cached tree. Its read token is minted
        // first so only the reads are counted.
        let cold = github_fake::host(&fake, &keys);
        cold.read_ref(repo.id, "draft").await.unwrap();
        let before = calls();
        let tree = cold.read_tree(repo.id, &commit).await.unwrap();
        assert_eq!(tree.len(), n);
        for e in &tree {
            let body = cold.read_file(repo.id, &commit, &e.path).await.unwrap();
            assert_eq!(body.as_deref(), Some(e.path.as_bytes()));
        }
        let cold_calls = calls() - before;
        assert!(cold_calls <= 2 + n, "{cold_calls} calls for {n} files");

        // Warm: one call per file, and none for a path the commit does not hold.
        let before = calls();
        for e in &tree {
            cold.read_file(repo.id, &commit, &e.path).await.unwrap();
        }
        assert_eq!(
            cold.read_file(repo.id, &commit, "src/absent.ts")
                .await
                .unwrap(),
            None
        );
        assert_eq!(calls() - before, n);

        // Reading files without listing the tree first has the same bound.
        let direct = github_fake::host(&fake, &keys);
        direct.read_ref(repo.id, "draft").await.unwrap();
        let before = calls();
        for e in &tree {
            direct.read_file(repo.id, &commit, &e.path).await.unwrap();
        }
        let direct_calls = calls() - before;
        assert!(direct_calls <= 2 + n, "{direct_calls} calls for {n} files");

        // An unknown commit is still NotFound, and is not remembered.
        let missing = "0123456789abcdef0123456789abcdef01234567";
        assert!(matches!(
            direct.read_file(repo.id, missing, "src/absent.ts").await,
            Err(SourceError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn a_run_from_another_branch_event_or_workflow_file_is_never_taken() {
        let Some((host, fake, _keys)) = setup().await else {
            return;
        };
        let repo = host
            .provision_repo(&provision("gh0000000007"))
            .await
            .unwrap();
        // Look-alikes carrying the release's run name, each newer than the last.
        let add_lookalikes = || {
            fake.with(|s| {
                for (branch, event, workflow) in [
                    ("evil", "workflow_dispatch", github_fake::WORKFLOW),
                    ("main", "push", github_fake::WORKFLOW),
                    ("main", "workflow_dispatch", "copy.yml"),
                ] {
                    let run = s.run_json("rel-7", branch, event, workflow);
                    s.runs.push(run);
                }
            })
        };
        add_lookalikes();
        for unfiltered in [false, true] {
            fake.with(|s| s.ignore_run_filters = unfiltered);
            assert_eq!(host.find_build("rel-7").await.unwrap(), None);
        }
        // None of them stops the real build from being dispatched.
        let dispatch = BuildDispatch {
            release_id: "rel-7".into(),
            app_id: "gh0000000007".into(),
            repo_id: repo.id,
            source_commit: "a".repeat(40),
            template_version: "2026.12".into(),
        };
        host.dispatch_build(&dispatch).await.unwrap();
        assert_eq!(fake.with(|s| s.dispatches.len()), 1);
        let genuine = fake.with(|s| s.runs.last().unwrap()["id"].as_u64().unwrap());
        add_lookalikes();
        for unfiltered in [false, true] {
            fake.with(|s| s.ignore_run_filters = unfiltered);
            let run = host.find_build("rel-7").await.unwrap().unwrap();
            assert_eq!(run.run_id, genuine, "unfiltered: {unfiltered}");
        }
        // GitHub is asked for dispatched runs of the pipeline ref only.
        let lists: Vec<String> = fake.with(|s| {
            s.calls
                .iter()
                .filter(|c| c.contains("/runs?"))
                .cloned()
                .collect()
        });
        assert!(!lists.is_empty());
        for call in &lists {
            assert!(
                call.contains("event=workflow_dispatch") && call.contains("branch=main"),
                "{call}"
            );
        }

        // A `path` with an `@ref` suffix is accepted only when it names the pipeline ref.
        let run_with_path = |path: &str| -> GhRun {
            let mut run = fake.with(|s| s.run_json("rel-8", "main", "workflow_dispatch", "x"));
            run["path"] = json!(path);
            serde_json::from_value(run).unwrap()
        };
        let file = format!(".github/workflows/{}", github_fake::WORKFLOW);
        for (suffix, ok) in [
            ("", true),
            ("@main", true),
            ("@refs/heads/main", true),
            ("@evil", false),
            ("@refs/heads/evil", false),
            ("x", false),
        ] {
            let run = run_with_path(&format!("{file}{suffix}"));
            assert_eq!(host.is_pipeline_run(&run), ok, "{suffix}");
        }
        assert_tokens_are_narrow(&fake);
    }

    #[tokio::test]
    async fn a_repository_is_never_adopted_by_name() {
        let Some((host, fake, _keys)) = setup().await else {
            return;
        };
        let squatter = fake.with(|s| s.add_repo("app-gh0000000002", true));
        let err = host
            .provision_repo(&provision("gh0000000002"))
            .await
            .unwrap_err();
        assert!(matches!(err, SourceError::Denied(_)), "{err:?}");
        fake.with(|s| {
            let r = &s.repos[&squatter];
            assert!(r.props.is_empty());
            assert!(
                r.actions_enabled,
                "an unstamped repository must not be touched"
            );
        });

        // A stamped repository that someone made public is refused, not returned.
        let public = fake.with(|s| {
            let id = s.add_repo("app-gh0000000003", false);
            let r = s.repos.get_mut(&id).unwrap();
            r.props
                .insert(stamps::REPO_APP_ID.into(), "gh0000000003".into());
            r.props.insert(stamps::REPO_SLUG.into(), "x".into());
            id
        });
        let err = host
            .provision_repo(&provision("gh0000000003"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SourceError::Denied(ref m) if m.contains("not private")),
            "{err:?}"
        );
        assert_eq!(
            host.get_repo(public).await.unwrap().map(|r| r.private),
            Some(false)
        );
        assert_tokens_are_narrow(&fake);
    }

    #[tokio::test]
    async fn a_repeated_commit_uploads_nothing_and_unchanged_blobs_are_reused() {
        let Some((host, fake, _keys)) = setup().await else {
            return;
        };
        let repo = host
            .provision_repo(&provision("gh0000000004"))
            .await
            .unwrap();
        let files = [("README.md", "one"), ("src/a.ts", "a"), ("src/b.ts", "b")];
        let first = host
            .create_commit(repo.id, &spec(None, &files))
            .await
            .unwrap();
        assert_eq!(fake.with(|s| s.blob_posts), 3);
        let again = host
            .create_commit(repo.id, &spec(None, &files))
            .await
            .unwrap();
        assert_eq!(again, first);
        assert_eq!(
            fake.with(|s| s.blob_posts),
            3,
            "a retry must not upload blobs"
        );
        assert_eq!(
            host.advance_ref(repo.id, "draft", None, &first)
                .await
                .unwrap(),
            RefAdvance::Advanced
        );

        let changed = [("README.md", "two"), ("src/a.ts", "a"), ("src/b.ts", "b")];
        let second = host
            .create_commit(repo.id, &spec(Some(&first), &changed))
            .await
            .unwrap();
        assert_eq!(
            fake.with(|s| s.blob_posts),
            4,
            "only the changed file is uploaded"
        );
        assert_eq!(
            host.advance_ref(repo.id, "draft", Some(&first), &second)
                .await
                .unwrap(),
            RefAdvance::Advanced
        );
        assert_eq!(
            host.advance_ref(repo.id, "draft", Some(&first), &second)
                .await
                .unwrap(),
            RefAdvance::AlreadyAt
        );
        // A stale parent is a conflict; a backwards move is refused, never forced.
        assert_eq!(
            host.advance_ref(repo.id, "draft", Some(&first), &first)
                .await
                .unwrap(),
            RefAdvance::Conflict {
                actual: Some(second.clone())
            }
        );
        assert_eq!(
            host.advance_ref(repo.id, "draft", Some(&second), &first)
                .await
                .unwrap(),
            RefAdvance::NotFastForward
        );
        // A repository rule answers with the same status; that is not a stale commit.
        fake.with(|s| s.refuse_ref_updates = true);
        let third = host
            .create_commit(repo.id, &spec(Some(&second), &[("a", "3")]))
            .await
            .unwrap();
        assert!(matches!(
            host.advance_ref(repo.id, "draft", Some(&second), &third)
                .await,
            Err(SourceError::Denied(_))
        ));
        assert_eq!(host.read_ref(repo.id, "draft").await.unwrap(), Some(second));
    }

    #[tokio::test]
    async fn a_release_is_dispatched_once() {
        let Some((host, fake, _keys)) = setup().await else {
            return;
        };
        let repo = host
            .provision_repo(&provision("gh0000000005"))
            .await
            .unwrap();
        let mut dispatch = BuildDispatch {
            release_id: "rel-1".into(),
            app_id: "gh0000000005".into(),
            repo_id: repo.id,
            source_commit: "a".repeat(40),
            template_version: "2026.12".into(),
        };
        host.dispatch_build(&dispatch).await.unwrap();
        host.dispatch_build(&dispatch).await.unwrap();
        let sent = fake.with(|s| s.dispatches.clone());
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["ref"], "main");
        assert_eq!(sent[0]["inputs"]["repo_id"], json!(repo.id.to_string()));
        assert_eq!(sent[0]["inputs"]["release_id"], "rel-1");
        let run = host.find_build("rel-1").await.unwrap().unwrap();
        assert_eq!(run.artifact_name, "image-rel-1");
        assert_eq!(run.state, BuildRunState::Queued);
        assert_eq!(run.pipeline_commit.len(), 40);

        // A run that has not appeared yet does not lead to a second dispatch.
        fake.with(|s| s.hide_runs = true);
        dispatch.release_id = "rel-2".into();
        host.dispatch_build(&dispatch).await.unwrap();
        host.dispatch_build(&dispatch).await.unwrap();
        assert_eq!(fake.with(|s| s.dispatches.len()), 2);

        // Nor does one that GitHub took but did not answer, whether or not its run shows.
        fake.with(|s| s.drop_dispatch_answers = true);
        dispatch.release_id = "rel-3".into();
        for _ in 0..2 {
            assert!(matches!(
                host.dispatch_build(&dispatch).await,
                Err(SourceError::Unavailable(_))
            ));
        }
        assert_eq!(fake.with(|s| s.dispatches.len()), 3);
        fake.with(|s| s.hide_runs = false);
        host.dispatch_build(&dispatch).await.unwrap();
        assert_eq!(fake.with(|s| s.dispatches.len()), 3);
        assert_tokens_are_narrow(&fake);
    }

    #[test]
    fn failures_map_to_retryable_or_final_errors() {
        assert!(matches!(
            classify(404, false, "", "x"),
            SourceError::NotFound(_)
        ));
        assert!(matches!(
            classify(401, false, "", "x"),
            SourceError::Denied(_)
        ));
        assert!(matches!(
            classify(403, false, "Resource not accessible", "x"),
            SourceError::Denied(_)
        ));
        assert!(matches!(
            classify(403, true, "", "x"),
            SourceError::Unavailable(_)
        ));
        assert!(matches!(
            classify(403, false, "You have exceeded a secondary rate limit", "x"),
            SourceError::Unavailable(_)
        ));
        assert!(matches!(
            classify(429, false, "", "x"),
            SourceError::Unavailable(_)
        ));
        assert!(matches!(
            classify(422, false, "policy", "x"),
            SourceError::Denied(_)
        ));
        assert!(matches!(
            classify(502, false, "", "x"),
            SourceError::Unavailable(_)
        ));
        assert!(matches!(
            classify(400, false, "", "x"),
            SourceError::Invalid(_)
        ));
    }

    #[test]
    fn run_states_follow_status_and_conclusion() {
        assert_eq!(run_state(Some("queued"), None), BuildRunState::Queued);
        assert_eq!(run_state(Some("waiting"), None), BuildRunState::Queued);
        assert_eq!(run_state(Some("in_progress"), None), BuildRunState::Running);
        assert_eq!(
            run_state(Some("completed"), Some("success")),
            BuildRunState::Succeeded
        );
        for c in ["failure", "cancelled", "timed_out", "skipped"] {
            assert_eq!(run_state(Some("completed"), Some(c)), BuildRunState::Failed);
        }
    }

    #[test]
    fn configuration_errors_never_echo_key_material() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.pem");
        std::fs::write(&bad, "not a key: SECRET-MARKER-123").unwrap();
        let config = |api_url: &str| GitHubConfig {
            api_url: api_url.into(),
            org: "contoso-apps".into(),
            provisioning_app_id: "101".into(),
            provisioning_key_path: bad.clone(),
            content_app_id: "202".into(),
            content_key_path: bad.clone(),
            pipeline_repo: "contoso-platform/app-pipeline".into(),
            pipeline_workflow: "app-release.yml".into(),
            pipeline_ref: "main".into(),
        };
        let err = GitHubHost::new(config("https://api.github.example.com")).unwrap_err();
        assert!(matches!(err, SourceError::Invalid(_)));
        assert!(!err.to_string().contains("SECRET-MARKER"), "{err}");
        // Tokens never travel over plain HTTP except to a loopback fake.
        let err = GitHubHost::new(config("http://api.github.example.com")).unwrap_err();
        assert!(err.to_string().contains("https"), "{err}");
    }
}
