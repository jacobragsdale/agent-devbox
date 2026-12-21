//! A mock pod API and workspace fixtures shared by the crate's tests.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_devbox_protocol::{
    app_routes, limits, reasons, routes, tree_digest, Envelope, ErrorBody, ErrorCode, FrozenFile,
    PodAppContext, PodStopRequest, RejectedFile, SaveRequest, SaveResponse, SaveStatus, SourceFile,
    SourceSnapshot,
};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::Value;

use crate::api::PodApi;
use crate::project::AppWorkspace;
use crate::util::sha256_hex;

pub const TOKEN: &str = "pod-test-token-0123";

#[derive(Debug, Clone)]
pub enum SaveMode {
    /// Accept every file.
    Accept,
    /// Refuse these paths and keep their previous saved version.
    Reject(Vec<String>),
    /// Refuse the whole save as the server's validator would for a frozen file.
    Frozen(Vec<String>),
    /// Refuse every save with HTTP 409 and this `details.reason`.
    Refuse(&'static str),
}

/// How the next save's answer is lost. The handler then waits far longer than a test's
/// save timeout, so the helper sees no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stall {
    /// The request is lost before the server acts on it.
    BeforeCommit,
    /// The server commits, then the answer is lost.
    AfterCommit,
}

#[derive(Debug)]
pub struct MockApi {
    /// The app. Its draft commit and digest always follow `draft`.
    pub app: Option<PodAppContext>,
    /// The draft head.
    pub draft: SourceSnapshot,
    pub save_mode: SaveMode,
    /// The next save stalls this way, once.
    pub stall: Option<Stall>,
    /// This many saves are refused with `app_busy` before one is acted on.
    pub busy: u32,
    pub saves: Vec<SaveRequest>,
    pub stops: Vec<Option<PodStopRequest>>,
    /// Answers of committed saves by request ID, as the server's operation rows keep them.
    answered: HashMap<String, SaveResponse>,
    commits: u32,
}

pub type Shared = Arc<Mutex<MockApi>>;

pub fn snapshot(commit: &str, files: &[(&str, &[u8], bool)]) -> SourceSnapshot {
    let files: Vec<SourceFile> = files
        .iter()
        .map(|(path, content, executable)| SourceFile {
            path: (*path).to_string(),
            executable: *executable,
            content_b64: BASE64.encode(content),
        })
        .collect();
    let digest = digest_of(&files);
    SourceSnapshot {
        commit: commit.to_string(),
        tree_digest: digest,
        files,
    }
}

pub fn digest_of(files: &[SourceFile]) -> String {
    let hashed: Vec<(String, bool, String)> = files
        .iter()
        .map(|f| {
            (
                f.path.clone(),
                f.executable,
                sha256_hex(&BASE64.decode(&f.content_b64).unwrap()),
            )
        })
        .collect();
    tree_digest(hashed.iter().map(|(p, x, s)| (p.as_str(), *x, s.as_str())))
}

pub fn app_context(draft: &SourceSnapshot, frozen: &[(&str, &[u8])]) -> PodAppContext {
    PodAppContext {
        app_id: "a1b2c3d4e5f6".into(),
        slug: "bond-tracker".into(),
        name: "Bond tracker".into(),
        template: "react-fastapi".into(),
        template_version: "1.0.0".into(),
        draft_commit: draft.commit.clone(),
        draft_tree_digest: draft.tree_digest.clone(),
        draft_saved_at: None,
        frozen_files: frozen
            .iter()
            .map(|(path, content)| FrozenFile {
                path: (*path).to_string(),
                sha256: sha256_hex(content),
            })
            .collect(),
    }
}

impl MockApi {
    pub fn new(app: Option<PodAppContext>, draft: SourceSnapshot) -> Shared {
        Arc::new(Mutex::new(Self {
            app,
            draft,
            save_mode: SaveMode::Accept,
            stall: None,
            busy: 0,
            saves: Vec::new(),
            stops: Vec::new(),
            answered: HashMap::new(),
            commits: 1,
        }))
    }

    /// Applies a save as the server does: a known request ID gets its first answer, a stale
    /// parent is refused, refused and skipped paths keep their saved version.
    fn apply_save(&mut self, req: &SaveRequest) -> Response {
        if self.busy > 0 {
            self.busy -= 1;
            return error(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "another source read or save of this app is in progress",
                serde_json::json!({ "reason": reasons::APP_BUSY }),
            );
        }
        if let Some(done) = self.answered.get(&req.request_id) {
            return Json(Envelope::ok(done.clone())).into_response();
        }
        if req.expected_parent != self.draft.commit {
            return error(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "the draft moved since this workspace was based on it",
                serde_json::json!({ "reason": reasons::SAVE_PARENT_MISMATCH }),
            );
        }
        let refused_paths = match self.save_mode.clone() {
            SaveMode::Accept => Vec::new(),
            SaveMode::Reject(paths) => paths,
            SaveMode::Frozen(paths) => {
                let files: Vec<RejectedFile> = paths
                    .iter()
                    .map(|p| RejectedFile {
                        path: p.clone(),
                        reason: reasons::FILE_FROZEN.into(),
                        detail: "this file was changed".into(),
                        line: None,
                    })
                    .collect();
                return error(
                    StatusCode::CONFLICT,
                    ErrorCode::Conflict,
                    "the save changes dependency files that the template version fixes",
                    serde_json::json!({ "reason": reasons::DEPENDENCIES_FROZEN, "files": files }),
                );
            }
            SaveMode::Refuse(reason) => {
                return error(
                    StatusCode::CONFLICT,
                    ErrorCode::Conflict,
                    "the save was refused",
                    serde_json::json!({ "reason": reason }),
                );
            }
        };
        let mut rejected: Vec<RejectedFile> = refused_paths
            .iter()
            .map(|p| RejectedFile {
                path: p.clone(),
                reason: reasons::FILE_SECRET.into(),
                detail: "line 1 looks like a key".into(),
                line: Some(1),
            })
            .collect();
        rejected.extend(req.skipped.iter().map(|s| RejectedFile {
            path: s.path.clone(),
            reason: reasons::FILE_TOO_LARGE.into(),
            detail: format!(
                "{} bytes; a saved file holds at most {}",
                s.size_bytes,
                limits::MAX_SAVE_FILE_BYTES
            ),
            line: None,
        }));
        let kept: Vec<&str> = rejected.iter().map(|r| r.path.as_str()).collect();
        let mut files: Vec<SourceFile> = req
            .files
            .iter()
            .filter(|f| !kept.contains(&f.path.as_str()))
            .cloned()
            .collect();
        for path in &kept {
            if let Some(previous) = self.draft.files.iter().find(|f| f.path == *path) {
                files.push(previous.clone());
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let digest = digest_of(&files);
        let parent = self.draft.commit.clone();
        // As the server: any file left out is `saved_partial`, with a commit only when the
        // tree changed.
        let changed = digest != self.draft.tree_digest;
        let status = if !rejected.is_empty() {
            SaveStatus::SavedPartial
        } else if changed {
            SaveStatus::Saved
        } else {
            SaveStatus::Unchanged
        };
        if changed {
            self.commits += 1;
            self.draft = SourceSnapshot {
                commit: format!("c{}", self.commits),
                tree_digest: digest.clone(),
                files,
            };
        }
        let resp = SaveResponse {
            status,
            commit: self.draft.commit.clone(),
            parent,
            saved_at: chrono::Utc::now(),
            tree_digest: digest,
            rejected,
        };
        if changed {
            self.answered.insert(req.request_id.clone(), resp.clone());
        }
        Json(Envelope::ok(resp)).into_response()
    }
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(&format!("Bearer {TOKEN}"))
}

fn error(status: StatusCode, code: ErrorCode, message: &str, details: Value) -> Response {
    let body: Envelope<Value> = Envelope::err_full(ErrorBody {
        code,
        message: message.into(),
        hint: None,
        details: Some(details),
    });
    (status, Json(body)).into_response()
}

async fn get_app(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let api = state.lock().unwrap();
    match api.app.clone() {
        Some(mut app) => {
            app.draft_commit = api.draft.commit.clone();
            app.draft_tree_digest = api.draft.tree_digest.clone();
            Json(Envelope::ok(app)).into_response()
        }
        None => error(
            StatusCode::NOT_FOUND,
            ErrorCode::NotFound,
            "this workspace has no app",
            serde_json::json!({}),
        ),
    }
}

async fn get_source(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(Envelope::ok(state.lock().unwrap().draft.clone())).into_response()
}

async fn post_save(
    State(state): State<Shared>,
    headers: HeaderMap,
    Json(req): Json<SaveRequest>,
) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (answer, stall) = {
        let mut api = state.lock().unwrap();
        api.saves.push(req.clone());
        let stall = api.stall.take();
        let answer = (stall != Some(Stall::BeforeCommit)).then(|| api.apply_save(&req));
        (answer, stall)
    };
    if stall.is_some() {
        // The client gives up long before this; its connection then drops this handler.
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    answer.unwrap_or_else(|| StatusCode::GATEWAY_TIMEOUT.into_response())
}

async fn post_stop(State(state): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let parsed = if body.is_empty() {
        None
    } else {
        Some(serde_json::from_slice::<PodStopRequest>(&body).unwrap())
    };
    state.lock().unwrap().stops.push(parsed);
    Json(serde_json::json!({"ok": true, "data": {}})).into_response()
}

pub async fn spawn_api(state: Shared) -> String {
    let app = Router::new()
        .route(app_routes::POD_APP, get(get_app))
        .route(app_routes::POD_APP_SOURCE, get(get_source))
        .route(app_routes::POD_APP_SAVE, post(post_save))
        .route(routes::POD_STOP, post(post_stop))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// A temporary workspace: `<tmp>/repo` (project), `<tmp>/.adb` (state), `<tmp>/token`.
pub struct Fixture {
    pub tmp: tempfile::TempDir,
    pub ws: AppWorkspace,
}

impl Fixture {
    pub fn new(api_url: Option<&str>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        let token_file = tmp.path().join("token");
        fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let api = api_url.map(|url| PodApi::new(url, &token_file).unwrap());
        let ws = AppWorkspace::new(&root, tmp.path().join(".adb"), api)
            .with_child_env(test_env(&home, &[]));
        Self { tmp, ws }
    }

    pub fn root(&self) -> &Path {
        &self.ws.project_root
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.ws.project_root.join(rel)
    }

    pub fn write(&self, rel: &str, content: &[u8]) {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    pub fn read(&self, rel: &str) -> Vec<u8> {
        fs::read(self.path(rel)).unwrap()
    }
}

/// A small environment for project commands: PATH, a private HOME and `extra`.
pub fn test_env(home: &Path, extra: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = vec![
        ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
        ("HOME".into(), home.as_os_str().to_owned()),
        ("LANG".into(), "C.UTF-8".into()),
    ];
    env.extend(
        extra
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
    );
    env
}

/// Sorted map of path to content under the project, excluding ignored directories.
pub fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    crate::project::scan_tree(root, true)
        .unwrap()
        .files
        .into_iter()
        .map(|f| (f.path, f.content.unwrap()))
        .collect()
}
