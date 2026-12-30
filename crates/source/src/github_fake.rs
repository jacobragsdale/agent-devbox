//! In-process fake of the GitHub REST endpoints [`crate::GitHubHost`] calls. It checks
//! App JWTs against public keys, issues installation tokens, and refuses any call whose
//! token does not cover the repository and permission, so the tests prove narrowing.
//! Git object IDs are real (see `objects`), and an empty repository answers 409 on Git
//! Data routes as GitHub does.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde_json::{json, Value};

use crate::config::GitHubConfig;
use crate::github::GitHubHost;
use crate::host::Signature;
use crate::objects::{commit_id, git_blob_id, tree_id};

pub(crate) const ORG: &str = "contoso-apps";
pub(crate) const PIPELINE_OWNER: &str = "contoso-platform";
pub(crate) const PIPELINE_NAME: &str = "app-pipeline";
pub(crate) const WORKFLOW: &str = "app-release.yml";
pub(crate) const PROVISIONING_APP: &str = "101";
pub(crate) const CONTENT_APP: &str = "202";
const PROVISIONING_INSTALLATION: u64 = 11;
const CONTENT_INSTALLATION: u64 = 22;
const PIPELINE_REPO_ID: u64 = 4242;

#[derive(Debug, Clone)]
pub(crate) struct TokenRequest {
    pub app_id: String,
    pub body: Value,
}

#[derive(Debug, Clone)]
struct Grant {
    app_id: String,
    repo_ids: Option<Vec<u64>>,
    repo_names: Option<Vec<String>>,
    perms: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
struct FakeCommit {
    tree: String,
    parents: Vec<String>,
    message: String,
    name: String,
    email: String,
    date: String,
}

#[derive(Debug, Default)]
pub(crate) struct FakeRepo {
    pub id: u64,
    pub name: String,
    pub private: bool,
    pub visibility: String,
    pub default_branch: Option<String>,
    pub actions_enabled: bool,
    pub props: BTreeMap<String, String>,
    blobs: HashMap<String, Vec<u8>>,
    /// Root tree ID to its flat `(path, mode, blob)` entries.
    trees: HashMap<String, Vec<(String, String, String)>>,
    commits: HashMap<String, FakeCommit>,
    pub refs: BTreeMap<String, String>,
}

#[derive(Default)]
pub(crate) struct FakeState {
    keys: Vec<(String, DecodingKey)>,
    /// Every request, as `METHOD /path?query`, token mints included.
    pub calls: Vec<String>,
    /// Requests made with an organization-wide installation token, as `METHOD /path`.
    pub org_wide_calls: Vec<String>,
    pub token_requests: Vec<TokenRequest>,
    grants: HashMap<String, Grant>,
    next_token: u64,
    pub repos: BTreeMap<u64, FakeRepo>,
    next_repo: u64,
    pub blob_posts: usize,
    pub dispatches: Vec<Value>,
    /// Workflow runs, oldest first.
    pub runs: Vec<Value>,
    pub hide_runs: bool,
    /// Answer run lists without applying the `event` and `branch` filters, to prove the
    /// host checks each run itself.
    pub ignore_run_filters: bool,
    /// GitHub accepts `custom_properties` on create; older hosts ignore it.
    pub ignore_create_properties: bool,
    /// A repository rule refuses every ref update.
    pub refuse_ref_updates: bool,
    /// Take a dispatch, then drop the connection.
    pub drop_dispatch_answers: bool,
    /// The property query is search-backed and can miss a fresh stamp.
    pub lag_property_search: bool,
}

pub(crate) struct Fake {
    pub base: String,
    pub state: Arc<Mutex<FakeState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fake {
    pub fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

pub(crate) struct TestKeys {
    _dir: tempfile::TempDir,
    pub provisioning: PathBuf,
    pub content: PathBuf,
    provisioning_pub: Vec<u8>,
    content_pub: Vec<u8>,
}

/// Two fresh RSA keys from `openssl`, or `None` when it is not installed. Nothing is
/// committed: the keys live in a temp directory for one test.
pub(crate) fn generate_keys() -> Option<TestKeys> {
    let dir = tempfile::tempdir().ok()?;
    let make = |name: &str| -> Option<(PathBuf, Vec<u8>)> {
        let key = dir.path().join(format!("{name}.pem"));
        let public = dir.path().join(format!("{name}.pub"));
        let ok = Command::new("openssl")
            .args(["genrsa", "-out"])
            .arg(&key)
            .arg("2048")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?
            .success()
            && Command::new("openssl")
                .args(["rsa", "-pubout", "-in"])
                .arg(&key)
                .arg("-out")
                .arg(&public)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .ok()?
                .success();
        ok.then(|| (key, std::fs::read(&public).ok()))
            .and_then(|(k, p)| p.map(|p| (k, p)))
    };
    let (provisioning, provisioning_pub) = make("provisioning")?;
    let (content, content_pub) = make("content")?;
    Some(TestKeys {
        _dir: dir,
        provisioning,
        content,
        provisioning_pub,
        content_pub,
    })
}

pub(crate) async fn start(keys: &TestKeys) -> Fake {
    let mut state = FakeState {
        next_repo: 5000,
        ..FakeState::default()
    };
    state.keys.push((
        PROVISIONING_APP.into(),
        DecodingKey::from_rsa_pem(&keys.provisioning_pub).unwrap(),
    ));
    state.keys.push((
        CONTENT_APP.into(),
        DecodingKey::from_rsa_pem(&keys.content_pub).unwrap(),
    ));
    let state = Arc::new(Mutex::new(state));
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Fake { base, state, task }
}

pub(crate) fn config(fake: &Fake, keys: &TestKeys) -> GitHubConfig {
    GitHubConfig {
        api_url: fake.base.clone(),
        org: ORG.into(),
        provisioning_app_id: PROVISIONING_APP.into(),
        provisioning_key_path: keys.provisioning.clone(),
        content_app_id: CONTENT_APP.into(),
        content_key_path: keys.content.clone(),
        pipeline_repo: format!("{PIPELINE_OWNER}/{PIPELINE_NAME}"),
        pipeline_workflow: WORKFLOW.into(),
        pipeline_ref: "main".into(),
    }
}

pub(crate) fn host(fake: &Fake, keys: &TestKeys) -> GitHubHost {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    GitHubHost::with_client(config(fake, keys), client).unwrap()
}

async fn handle(
    State(state): State<Arc<Mutex<FakeState>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (status, value) = {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.route(&method, &uri, &headers, &body)
    };
    let status = axum::http::StatusCode::from_u16(status).unwrap();
    if status == axum::http::StatusCode::NO_CONTENT {
        return status.into_response();
    }
    (status, axum::Json(value)).into_response()
}

fn fail(status: u16, message: &str) -> (u16, Value) {
    (status, json!({ "message": message }))
}

fn level_ok(granted: Option<&String>, needed: &str) -> bool {
    matches!(
        (granted.map(String::as_str), needed),
        (Some("write"), _) | (Some("read"), "read")
    )
}

impl FakeState {
    fn route(
        &mut self,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        body: &[u8],
    ) -> (u16, Value) {
        if headers
            .get("x-github-api-version")
            .and_then(|v| v.to_str().ok())
            != Some("2022-11-28")
            || headers.get("user-agent").is_none()
        {
            return fail(400, "missing API version or user agent");
        }
        let path = uri.path();
        self.calls.push(match uri.query() {
            Some(q) => format!("{method} {path}?{q}"),
            None => format!("{method} {path}"),
        });
        let query: HashMap<String, String> = uri
            .query()
            .map(|q| {
                url::form_urlencoded::parse(q.as_bytes())
                    .into_owned()
                    .collect()
            })
            .unwrap_or_default();
        let body: Value = if body.is_empty() {
            Value::Null
        } else {
            match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => return fail(400, "bad JSON"),
            }
        };
        let bearer = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_string();
        let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();

        // App JWT routes.
        match (method.as_str(), segs.as_slice()) {
            ("GET", ["orgs", org, "installation"]) => {
                let Some(app) = self.verify_jwt(&bearer) else {
                    return fail(401, "bad JWT");
                };
                if *org != ORG {
                    return fail(404, "Not Found");
                }
                return (200, json!({ "id": installation_of(&app) }));
            }
            ("GET", ["repos", owner, name, "installation"]) => {
                let Some(app) = self.verify_jwt(&bearer) else {
                    return fail(401, "bad JWT");
                };
                if (*owner, *name) == (PIPELINE_OWNER, PIPELINE_NAME) && app == PROVISIONING_APP {
                    return (200, json!({ "id": PROVISIONING_INSTALLATION }));
                }
                return fail(404, "Not Found");
            }
            ("POST", ["app", "installations", installation, "access_tokens"]) => {
                let Some(app) = self.verify_jwt(&bearer) else {
                    return fail(401, "bad JWT");
                };
                if installation.parse::<u64>().ok() != Some(installation_of(&app)) {
                    return fail(404, "Not Found");
                }
                return self.mint(app, body);
            }
            _ => {}
        }

        let Some(grant) = self.grants.get(&bearer).cloned() else {
            return fail(401, "Bad credentials");
        };
        let covers_id =
            |repos: &BTreeMap<u64, FakeRepo>, id: u64| match (&grant.repo_ids, &grant.repo_names) {
                (Some(ids), _) => ids.contains(&id),
                (None, Some(names)) => repos.get(&id).is_some_and(|r| names.contains(&r.name)),
                (None, None) => true,
            };
        let has = |perm: &str, level: &str| level_ok(grant.perms.get(perm), level);
        let org_wide = grant.repo_ids.is_none() && grant.repo_names.is_none();
        if org_wide {
            self.org_wide_calls.push(format!("{method} {path}"));
        }

        match (method.as_str(), segs.as_slice()) {
            ("GET", ["orgs", ORG, "properties", "values"]) => {
                if !org_wide || !has("organization_custom_properties", "read") {
                    return fail(403, "Resource not accessible by integration");
                }
                let wanted = query
                    .get("repository_query")
                    .and_then(|q| q.strip_prefix("props.perch-app-id:"))
                    .map(str::to_string);
                if wanted.is_some() && self.lag_property_search {
                    return (200, json!([]));
                }
                let items: Vec<Value> = self
                    .repos
                    .values()
                    .filter(|r| {
                        wanted
                            .as_ref()
                            .is_none_or(|w| r.props.get("perch-app-id") == Some(w))
                    })
                    .map(|r| {
                        json!({
                            "repository_id": r.id,
                            "repository_name": r.name,
                            "repository_full_name": format!("{ORG}/{}", r.name),
                            "properties": props_json(&r.props),
                        })
                    })
                    .collect();
                (200, Value::Array(page(items, &query)))
            }
            ("POST", ["orgs", ORG, "repos"]) => {
                if !org_wide || !has("administration", "write") {
                    return fail(403, "Resource not accessible by integration");
                }
                let name = body["name"].as_str().unwrap_or_default().to_string();
                if self.repos.values().any(|r| r.name == name) {
                    return (
                        422,
                        json!({
                            "message": "Repository creation failed.",
                            "errors": [{ "resource": "Repository", "code": "custom", "field": "name", "message": "name already exists on this account" }],
                        }),
                    );
                }
                let id = self.add_repo(&name, body["private"].as_bool().unwrap_or(false));
                if !self.ignore_create_properties {
                    if let Some(props) = body["custom_properties"].as_object() {
                        let repo = self.repos.get_mut(&id).unwrap();
                        for (k, v) in props {
                            repo.props
                                .insert(k.clone(), v.as_str().unwrap_or_default().into());
                        }
                    }
                }
                (201, self.repo_json(id))
            }
            ("GET", ["repos", ORG, name]) => {
                let Some(id) = self.repos.values().find(|r| r.name == *name).map(|r| r.id) else {
                    return fail(404, "Not Found");
                };
                if !covers_id(&self.repos, id) {
                    return fail(404, "Not Found");
                }
                (200, self.repo_json(id))
            }
            (
                "POST",
                ["repos", PIPELINE_OWNER, PIPELINE_NAME, "actions", "workflows", WORKFLOW, "dispatches"],
            ) => {
                if !self.covers_pipeline(&grant) || !has("actions", "write") {
                    return fail(403, "Resource not accessible by integration");
                }
                self.dispatches.push(body.clone());
                let release = body["inputs"]["release_id"].as_str().unwrap_or_default();
                let branch = body["ref"].as_str().unwrap_or_default();
                let run = self.run_json(release, branch, "workflow_dispatch", WORKFLOW);
                self.runs.push(run);
                assert!(!self.drop_dispatch_answers, "drops the connection");
                (204, Value::Null)
            }
            (
                "GET",
                ["repos", PIPELINE_OWNER, PIPELINE_NAME, "actions", "workflows", WORKFLOW, "runs"],
            ) => {
                if !self.covers_pipeline(&grant) || !has("actions", "read") {
                    return fail(403, "Resource not accessible by integration");
                }
                // `event` filters on the run's event, `branch` on its head branch.
                let wanted = |run: &Value, param: &str, field: &str| {
                    self.ignore_run_filters
                        || query
                            .get(param)
                            .is_none_or(|want| run[field].as_str() == Some(want.as_str()))
                };
                let runs: Vec<Value> = if self.hide_runs {
                    Vec::new()
                } else {
                    self.runs
                        .iter()
                        .rev()
                        .filter(|run| {
                            wanted(run, "event", "event") && wanted(run, "branch", "head_branch")
                        })
                        .cloned()
                        .collect()
                };
                let total = runs.len();
                (
                    200,
                    json!({ "total_count": total, "workflow_runs": page(runs, &query) }),
                )
            }
            (_, ["repositories", id, rest @ ..]) => {
                let Ok(id) = id.parse::<u64>() else {
                    return fail(404, "Not Found");
                };
                if !self.repos.contains_key(&id) || !covers_id(&self.repos, id) {
                    return fail(404, "Not Found");
                }
                self.repo_route(method.as_str(), id, rest, &query, &body, &has)
            }
            _ => fail(404, "Not Found"),
        }
    }

    fn repo_route(
        &mut self,
        method: &str,
        id: u64,
        rest: &[&str],
        query: &HashMap<String, String>,
        body: &Value,
        has: &dyn Fn(&str, &str) -> bool,
    ) -> (u16, Value) {
        let denied = || fail(403, "Resource not accessible by integration");
        let empty = self.repos[&id].refs.is_empty();
        let is_empty = || fail(409, "Git Repository is empty.");
        match (method, rest) {
            ("GET", []) => (200, self.repo_json(id)),
            ("PATCH", []) => {
                if !has("administration", "write") {
                    return denied();
                }
                let repo = self.repos.get_mut(&id).unwrap();
                if let Some(branch) = body["default_branch"].as_str() {
                    if !repo.refs.contains_key(branch) {
                        return fail(422, "Invalid default branch");
                    }
                    repo.default_branch = Some(branch.into());
                }
                (200, self.repo_json(id))
            }
            ("GET", ["actions", "permissions"]) => {
                if !has("administration", "read") {
                    return denied();
                }
                (
                    200,
                    json!({ "enabled": self.repos[&id].actions_enabled, "allowed_actions": "all" }),
                )
            }
            ("PUT", ["actions", "permissions"]) => {
                if !has("administration", "write") {
                    return denied();
                }
                self.repos.get_mut(&id).unwrap().actions_enabled =
                    body["enabled"].as_bool().unwrap_or(true);
                (204, Value::Null)
            }
            ("GET", ["properties", "values"]) => (200, props_json(&self.repos[&id].props)),
            ("PATCH", ["properties", "values"]) => {
                if !has("repository_custom_properties", "write") {
                    return denied();
                }
                let repo = self.repos.get_mut(&id).unwrap();
                for p in body["properties"].as_array().cloned().unwrap_or_default() {
                    let name = p["property_name"].as_str().unwrap_or_default().to_string();
                    match p["value"].as_str() {
                        Some(v) => repo.props.insert(name, v.into()),
                        None => repo.props.remove(&name),
                    };
                }
                (204, Value::Null)
            }
            ("GET", ["branches"]) => {
                if !has("contents", "read") {
                    return denied();
                }
                let list: Vec<Value> = self.repos[&id]
                    .refs
                    .iter()
                    .map(|(name, sha)| json!({ "name": name, "commit": { "sha": sha } }))
                    .collect();
                (200, Value::Array(list))
            }
            ("PUT", ["contents", path @ ..]) => {
                if !has("contents", "write") {
                    return denied();
                }
                if !empty {
                    return fail(
                        422,
                        "fake: contents writes are only modelled on empty repositories",
                    );
                }
                let content = B64
                    .decode(body["content"].as_str().unwrap_or_default())
                    .unwrap_or_default();
                let path = path.join("/");
                let branch = body["branch"].as_str().unwrap_or("main").to_string();
                let blob = git_blob_id(&content);
                let tree = tree_id([(path.as_str(), false, blob.as_str())]).unwrap();
                let c = &body["committer"];
                let commit = self.store_commit(
                    id,
                    tree.clone(),
                    Vec::new(),
                    body["message"].as_str().unwrap_or_default(),
                    c,
                );
                let repo = self.repos.get_mut(&id).unwrap();
                repo.blobs.insert(blob.clone(), content);
                repo.trees.insert(tree, vec![(path, "100644".into(), blob)]);
                repo.refs.insert(branch.clone(), commit.clone());
                repo.default_branch = Some(branch);
                (201, json!({ "commit": { "sha": commit } }))
            }
            ("GET", ["git", "ref", "heads", branch @ ..]) => {
                if !has("contents", "read") {
                    return denied();
                }
                if empty {
                    return is_empty();
                }
                match self.repos[&id].refs.get(&branch.join("/")) {
                    Some(sha) => (
                        200,
                        json!({ "ref": format!("refs/heads/{}", branch.join("/")), "object": { "sha": sha, "type": "commit" } }),
                    ),
                    None => fail(404, "Not Found"),
                }
            }
            ("POST", ["git", "refs"]) => {
                if !has("contents", "write") {
                    return denied();
                }
                if empty {
                    return is_empty();
                }
                let full = body["ref"].as_str().unwrap_or_default();
                let sha = body["sha"].as_str().unwrap_or_default().to_string();
                let Some(branch) = full.strip_prefix("refs/heads/") else {
                    return fail(422, "fake: only branches");
                };
                let repo = self.repos.get_mut(&id).unwrap();
                if repo.refs.contains_key(branch) {
                    return fail(422, "Reference already exists");
                }
                if !repo.commits.contains_key(&sha) {
                    return fail(422, "Object does not exist");
                }
                repo.refs.insert(branch.into(), sha.clone());
                (201, json!({ "ref": full, "object": { "sha": sha } }))
            }
            ("PATCH", ["git", "refs", "heads", branch @ ..]) => {
                if !has("contents", "write") {
                    return denied();
                }
                let branch = branch.join("/");
                let sha = body["sha"].as_str().unwrap_or_default().to_string();
                let force = body["force"].as_bool().unwrap_or(false);
                let repo = self.repos.get_mut(&id).unwrap();
                let Some(current) = repo.refs.get(&branch).cloned() else {
                    return fail(422, "Reference does not exist");
                };
                if !repo.commits.contains_key(&sha) {
                    return fail(422, "Object does not exist");
                }
                if self.refuse_ref_updates {
                    return fail(422, "Repository rule violations found");
                }
                if !force && !is_ancestor(repo, &current, &sha) {
                    return fail(422, "Update is not a fast forward");
                }
                repo.refs.insert(branch.clone(), sha.clone());
                (
                    200,
                    json!({ "ref": format!("refs/heads/{branch}"), "object": { "sha": sha } }),
                )
            }
            ("DELETE", ["git", "refs", "heads", branch @ ..]) => {
                if !has("contents", "write") {
                    return denied();
                }
                let branch = branch.join("/");
                let repo = self.repos.get_mut(&id).unwrap();
                if repo.default_branch.as_deref() == Some(branch.as_str()) {
                    return fail(422, "Cannot delete the default branch");
                }
                if repo.refs.remove(&branch).is_none() {
                    return fail(422, "Reference does not exist");
                }
                (204, Value::Null)
            }
            ("POST", ["git", "blobs"]) => {
                if !has("contents", "write") {
                    return denied();
                }
                if empty {
                    return is_empty();
                }
                let Ok(content) = B64.decode(body["content"].as_str().unwrap_or_default()) else {
                    return fail(422, "bad base64");
                };
                let sha = git_blob_id(&content);
                self.blob_posts += 1;
                self.repos
                    .get_mut(&id)
                    .unwrap()
                    .blobs
                    .insert(sha.clone(), content);
                (201, json!({ "sha": sha }))
            }
            ("GET", ["git", "blobs", sha]) => {
                if !has("contents", "read") {
                    return denied();
                }
                let Some(content) = self.repos[&id].blobs.get(*sha) else {
                    return fail(404, "Not Found");
                };
                // GitHub wraps base64 at 60 columns.
                let encoded = B64.encode(content);
                let wrapped: Vec<String> = encoded
                    .as_bytes()
                    .chunks(60)
                    .map(|c| String::from_utf8_lossy(c).into_owned())
                    .collect();
                (
                    200,
                    json!({ "sha": sha, "size": content.len(), "encoding": "base64", "content": wrapped.join("\n") }),
                )
            }
            ("POST", ["git", "trees"]) => {
                if !has("contents", "write") {
                    return denied();
                }
                if empty {
                    return is_empty();
                }
                if !body["base_tree"].is_null() {
                    return fail(422, "fake: base_tree is never expected");
                }
                let repo = self.repos.get_mut(&id).unwrap();
                let mut entries = Vec::new();
                for e in body["tree"].as_array().cloned().unwrap_or_default() {
                    let sha = e["sha"].as_str().unwrap_or_default().to_string();
                    if e["type"] != "blob" || !repo.blobs.contains_key(&sha) {
                        return fail(422, "tree entry refers to a missing blob");
                    }
                    entries.push((
                        e["path"].as_str().unwrap_or_default().to_string(),
                        e["mode"].as_str().unwrap_or_default().to_string(),
                        sha,
                    ));
                }
                let Ok(sha) = tree_id(
                    entries
                        .iter()
                        .map(|(p, m, s)| (p.as_str(), m == "100755", s.as_str())),
                ) else {
                    return fail(422, "bad tree");
                };
                repo.trees.insert(sha.clone(), entries);
                (201, json!({ "sha": sha, "truncated": false }))
            }
            ("GET", ["git", "trees", sha]) => {
                if !has("contents", "read") {
                    return denied();
                }
                let repo = &self.repos[&id];
                let Some(entries) = repo.trees.get(*sha) else {
                    return fail(404, "Not Found");
                };
                let mut out = Vec::new();
                let mut dirs = HashSet::new();
                for (path, mode, blob) in entries {
                    let mut prefix = String::new();
                    for seg in path
                        .split('/')
                        .collect::<Vec<_>>()
                        .split_last()
                        .map(|x| x.1)
                        .unwrap_or(&[])
                    {
                        if !prefix.is_empty() {
                            prefix.push('/');
                        }
                        prefix.push_str(seg);
                        if dirs.insert(prefix.clone()) {
                            out.push(json!({ "path": prefix, "mode": "040000", "type": "tree", "sha": "0".repeat(40) }));
                        }
                    }
                    let size = repo.blobs.get(blob).map_or(0, Vec::len);
                    out.push(json!({ "path": path, "mode": mode, "type": "blob", "sha": blob, "size": size }));
                }
                (200, json!({ "sha": sha, "tree": out, "truncated": false }))
            }
            ("GET", ["git", "commits", sha]) => {
                if !has("contents", "read") {
                    return denied();
                }
                if empty {
                    return is_empty();
                }
                match self.repos[&id].commits.get(*sha) {
                    Some(c) => (200, commit_json(sha, c)),
                    None => fail(404, "Not Found"),
                }
            }
            ("POST", ["git", "commits"]) => {
                if !has("contents", "write") {
                    return denied();
                }
                if empty {
                    return is_empty();
                }
                if body["author"] != body["committer"] {
                    return fail(422, "fake: author and committer differ");
                }
                let tree = body["tree"].as_str().unwrap_or_default().to_string();
                let parents: Vec<String> = body["parents"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect();
                let repo = &self.repos[&id];
                if !repo.trees.contains_key(&tree)
                    || parents.iter().any(|p| !repo.commits.contains_key(p))
                {
                    return fail(422, "tree or parent does not exist");
                }
                let sha = self.store_commit(
                    id,
                    tree,
                    parents,
                    body["message"].as_str().unwrap_or_default(),
                    &body["author"],
                );
                (201, json!({ "sha": sha }))
            }
            ("GET", ["commits"]) => {
                if !has("contents", "read") {
                    return denied();
                }
                if empty {
                    return is_empty();
                }
                let repo = &self.repos[&id];
                let start = query.get("sha").cloned().unwrap_or_default();
                let mut cursor = repo.refs.get(&start).cloned().or(Some(start));
                let mut list = Vec::new();
                while let Some(sha) = cursor {
                    let Some(c) = repo.commits.get(&sha) else {
                        break;
                    };
                    list.push(json!({
                        "sha": sha,
                        "commit": {
                            "message": c.message,
                            "author": { "name": c.name, "email": c.email, "date": c.date },
                        },
                        "parents": c.parents.iter().map(|p| json!({ "sha": p })).collect::<Vec<_>>(),
                    }));
                    cursor = c.parents.first().cloned();
                }
                (200, Value::Array(page(list, query)))
            }
            _ => fail(404, "Not Found"),
        }
    }

    fn verify_jwt(&self, token: &str) -> Option<String> {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_required_spec_claims(&["exp", "iat", "iss"]);
        for (app, key) in &self.keys {
            if let Ok(data) = jsonwebtoken::decode::<Value>(token, key, &validation) {
                let iat = data.claims["iat"].as_i64()?;
                let exp = data.claims["exp"].as_i64()?;
                // GitHub refuses a JWT that lives longer than ten minutes.
                if data.claims["iss"] == app.as_str() && exp - iat <= 600 {
                    return Some(app.clone());
                }
            }
        }
        None
    }

    fn mint(&mut self, app: String, body: Value) -> (u16, Value) {
        self.token_requests.push(TokenRequest {
            app_id: app.clone(),
            body: body.clone(),
        });
        // GitHub grants every App `metadata: read`.
        let allowed: &[(&str, &str)] = if app == PROVISIONING_APP {
            &[
                ("administration", "write"),
                ("organization_custom_properties", "read"),
                ("repository_custom_properties", "write"),
                ("actions", "write"),
                ("metadata", "read"),
            ]
        } else {
            &[("contents", "write"), ("metadata", "read")]
        };
        let Some(perms) = body["permissions"].as_object() else {
            return fail(422, "fake: a token must name its permissions");
        };
        let mut granted = BTreeMap::new();
        for (k, v) in perms {
            let v = v.as_str().unwrap_or_default();
            let ok = allowed
                .iter()
                .any(|(name, max)| name == k && (v == *max || (v == "read" && *max == "write")));
            if !ok {
                return fail(
                    422,
                    "The permissions requested are not granted to this installation.",
                );
            }
            granted.insert(k.clone(), v.to_string());
        }
        let repo_ids: Option<Vec<u64>> = body["repository_ids"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_u64).collect());
        if let Some(ids) = &repo_ids {
            if ids.iter().any(|id| !self.repos.contains_key(id)) {
                return fail(
                    422,
                    "There is at least one repository that does not exist or is not accessible to the parent installation.",
                );
            }
        }
        let repo_names: Option<Vec<String>> = body["repositories"].as_array().map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        });
        if let Some(names) = &repo_names {
            let known =
                |n: &String| n == PIPELINE_NAME || self.repos.values().any(|r| &r.name == n);
            if !names.iter().all(known) {
                return fail(
                    422,
                    "There is at least one repository that does not exist or is not accessible to the parent installation.",
                );
            }
        }
        self.next_token += 1;
        let token = format!("fake-installation-token-{}", self.next_token);
        self.grants.insert(
            token.clone(),
            Grant {
                app_id: app,
                repo_ids,
                repo_names,
                perms: granted,
            },
        );
        let expires = chrono::Utc::now() + chrono::Duration::hours(1);
        (
            201,
            json!({ "token": token, "expires_at": expires.to_rfc3339() }),
        )
    }

    /// A run of `workflow` in the pipeline repository, as the runs list returns it. Use
    /// it to add a run nobody dispatched through the host.
    pub fn run_json(&self, release: &str, branch: &str, event: &str, workflow: &str) -> Value {
        let id = 7001 + self.runs.len() as u64;
        json!({
            "id": id,
            "name": "app-release",
            "display_title": format!("perch-release {release}"),
            "path": format!(".github/workflows/{workflow}"),
            "head_branch": branch,
            "event": event,
            "status": "queued",
            "conclusion": null,
            "run_attempt": 1,
            "head_sha": "c0ffee".repeat(7)[..40].to_string(),
            "html_url": format!("https://github.example.com/{PIPELINE_OWNER}/{PIPELINE_NAME}/actions/runs/{id}"),
            "created_at": format!("2026-12-20T12:{:02}:00Z", (id - 7000) % 60),
        })
    }

    fn covers_pipeline(&self, grant: &Grant) -> bool {
        grant.app_id == PROVISIONING_APP
            && match (&grant.repo_ids, &grant.repo_names) {
                (Some(ids), _) => ids.contains(&PIPELINE_REPO_ID),
                (None, Some(names)) => names.iter().any(|n| n == PIPELINE_NAME),
                (None, None) => true,
            }
    }

    /// Adds a repository the way GitHub creates one: Actions on, no properties, empty.
    pub fn add_repo(&mut self, name: &str, private: bool) -> u64 {
        self.next_repo += 1;
        let id = self.next_repo;
        self.repos.insert(
            id,
            FakeRepo {
                id,
                name: name.into(),
                private,
                visibility: if private { "private" } else { "public" }.into(),
                actions_enabled: true,
                ..FakeRepo::default()
            },
        );
        id
    }

    fn repo_json(&self, id: u64) -> Value {
        let r = &self.repos[&id];
        json!({
            "id": r.id,
            "name": r.name,
            "full_name": format!("{ORG}/{}", r.name),
            "private": r.private,
            "visibility": r.visibility,
            "default_branch": r.default_branch,
        })
    }

    fn store_commit(
        &mut self,
        id: u64,
        tree: String,
        parents: Vec<String>,
        message: &str,
        ident: &Value,
    ) -> String {
        let name = ident["name"].as_str().unwrap_or_default().to_string();
        let email = ident["email"].as_str().unwrap_or_default().to_string();
        let date = ident["date"].as_str().unwrap_or_default().to_string();
        let ts = chrono::DateTime::parse_from_rfc3339(&date)
            .map(|d| d.timestamp())
            .unwrap_or(0);
        let sha = commit_id(
            &tree,
            parents.first().map(String::as_str),
            &Signature {
                name: name.clone(),
                email: email.clone(),
            },
            ts,
            message,
        );
        self.repos.get_mut(&id).unwrap().commits.insert(
            sha.clone(),
            FakeCommit {
                tree,
                parents,
                message: message.into(),
                name,
                email,
                date,
            },
        );
        sha
    }
}

fn installation_of(app: &str) -> u64 {
    if app == PROVISIONING_APP {
        PROVISIONING_INSTALLATION
    } else {
        CONTENT_INSTALLATION
    }
}

fn props_json(props: &BTreeMap<String, String>) -> Value {
    Value::Array(
        props
            .iter()
            .map(|(k, v)| json!({ "property_name": k, "value": v }))
            .collect(),
    )
}

fn commit_json(sha: &str, c: &FakeCommit) -> Value {
    let ident = json!({ "name": c.name, "email": c.email, "date": c.date });
    json!({
        "sha": sha,
        "tree": { "sha": c.tree },
        "parents": c.parents.iter().map(|p| json!({ "sha": p })).collect::<Vec<_>>(),
        "message": c.message,
        "author": ident,
        "committer": ident,
    })
}

fn is_ancestor(repo: &FakeRepo, ancestor: &str, descendant: &str) -> bool {
    let mut stack = vec![descendant.to_string()];
    let mut seen = HashSet::new();
    while let Some(sha) = stack.pop() {
        if sha == ancestor {
            return true;
        }
        if seen.insert(sha.clone()) {
            if let Some(c) = repo.commits.get(&sha) {
                stack.extend(c.parents.iter().cloned());
            }
        }
    }
    false
}

fn page(items: Vec<Value>, query: &HashMap<String, String>) -> Vec<Value> {
    let per_page: usize = query
        .get("per_page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    let page: usize = query
        .get("page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    items
        .into_iter()
        .skip((page - 1) * per_page)
        .take(per_page)
        .collect()
}
