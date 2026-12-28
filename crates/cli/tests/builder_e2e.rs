//! The builder's commands through the real binary, against an API that keeps saved versions
//! the way the server does.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use agent_devbox_protocol::{
    Envelope, ErrorBody, ErrorCode, ExitCode, SaveRequest, SaveResponse, SaveStatus, SourceFile,
    SourceSnapshot,
};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use tempfile::TempDir;

const APP_ID: &str = "k3x9q2m7a1bc";
const AT: &str = "2026-12-20T09:00:00Z";

#[derive(Default)]
struct Server {
    versions: Vec<BTreeMap<String, String>>,
    saves: HashMap<String, SaveResponse>,
    /// The next save is stored, and its answer is lost.
    lose_next_answer: bool,
    /// The next save is begun and not stored: the server stopped half-way.
    stop_next_save: bool,
    begun: HashMap<String, BTreeMap<String, String>>,
    /// Another computer's push reached the preview first.
    overtaken: bool,
    checks: Value,
    creates: Vec<String>,
    asked: Vec<String>,
    envs: Vec<(&'static str, bool)>,
    live: bool,
}

type S = State<Arc<Mutex<Server>>>;

fn commit(n: usize) -> String {
    format!("{n:040x}")
}

fn ok(data: impl serde::Serialize) -> Response {
    Json(Envelope::ok(data)).into_response()
}

fn error(status: StatusCode, code: ErrorCode, message: &str, details: Option<Value>) -> Response {
    let body = ErrorBody {
        code,
        message: message.into(),
        hint: None,
        details,
    };
    (status, Json(Envelope::<Value>::err_full(body))).into_response()
}

fn app(live: bool) -> Value {
    json!({
        "id": APP_ID, "slug": "tracker", "name": "Tracker", "purpose": "Track things",
        "sbu": "fi", "env_id": "fi/web", "owner_id": "u1", "owner_upn": "alice@contoso.com",
        "state": "active", "template": "dashboard", "template_version": "1", "created_at": AT,
        "live_release": live.then_some(1),
    })
}

fn release(number: u32, version: usize) -> Value {
    json!({
        "app_id": APP_ID, "number": number, "release_id": format!("r{number}"),
        "source_commit": commit(version), "build": "built",
        "dev": { "requested": "serve", "observed": "serving", "revision": 1, "url": format!("https://tracker-r{number}.review.example.com/") },
        "prod": { "requested": "serve", "observed": "serving", "revision": 1, "url": "https://tracker.apps.example.com/" },
        "created_by_upn": "alice@contoso.com", "created_at": AT,
    })
}

fn confirmation(kind: &str) -> Value {
    json!({
        "id": "cf-1", "app_id": APP_ID, "kind": kind, "state": "pending", "required_role": "owner",
        "summary": "Do it", "url": "https://devbox.example.com/portal/confirm/cf-1", "expires_at": AT,
    })
}

async fn status(State(s): S) -> Response {
    let s = s.lock().unwrap();
    ok(json!({
        "app": app(s.live),
        "draft": { "commit": commit(s.versions.len()), "saved_at": AT, "ahead_of_latest_release": true },
        "live": s.live.then(|| release(1, 1)),
        "prod_viewers": 0, "summary": "Tracker was last saved.", "next_action": "Ask what to change next.",
    }))
}

async fn source(State(s): S, Query(q): Query<HashMap<String, String>>) -> Response {
    let s = s.lock().unwrap();
    assert_eq!(q["view"], "folder");
    let n = match q.get("commit") {
        Some(c) => usize::from_str_radix(c, 16).unwrap(),
        None => s.versions.len(),
    };
    let file = |(path, text): (&String, &String)| SourceFile {
        path: path.clone(),
        executable: false,
        content_b64: STANDARD.encode(text),
    };
    ok(SourceSnapshot {
        commit: commit(n),
        tree_digest: String::new(),
        files: s.versions[n - 1].iter().map(file).collect(),
        managed: vec!["frontend/package.json".into()],
        reference: vec![file((&"basis-ui.md".into(), &"# Basis UI\n".into()))],
    })
}

async fn save(State(s): S, Json(req): Json<SaveRequest>) -> Response {
    let mut s = s.lock().unwrap();
    if let Some(done) = s.saves.get(&req.request_id) {
        return ok(done);
    }
    let head = commit(s.versions.len());
    if req.expected_parent != head {
        let details = json!({ "reason": "save_parent_mismatch" });
        return error(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            "stale",
            Some(details),
        );
    }
    let files = req.files.iter().map(|f| {
        let text = STANDARD.decode(&f.content_b64).unwrap();
        (f.path.clone(), String::from_utf8(text).unwrap())
    });
    let files: BTreeMap<_, _> = files.collect();
    if s.begun.get(&req.request_id).is_some_and(|b| *b != files) {
        let details = json!({ "reason": "request_id_reused" });
        let (status, code) = (StatusCode::BAD_REQUEST, ErrorCode::InvalidInput);
        return error(status, code, "another project tree", Some(details));
    }
    if std::mem::take(&mut s.stop_next_save) {
        s.begun.insert(req.request_id, files);
        return (StatusCode::BAD_GATEWAY, "upstream closed").into_response();
    }
    s.versions.push(files);
    let done = SaveResponse {
        status: SaveStatus::Saved,
        commit: commit(s.versions.len()),
        parent: head,
        saved_at: AT.parse().unwrap(),
        tree_digest: String::new(),
        rejected: vec![],
    };
    s.saves.insert(req.request_id, done.clone());
    if std::mem::take(&mut s.lose_next_answer) {
        return (StatusCode::BAD_GATEWAY, "upstream closed").into_response();
    }
    ok(done)
}

async fn preview(State(s): S) -> Response {
    let s = s.lock().unwrap();
    let shown = s.versions.len() + usize::from(s.overtaken);
    ok(json!({
        "commit": commit(shown), "state": "ready", "finished": true, "has_screenshot": true,
        "url": "https://tracker-preview.review.example.com/", "checks": s.checks, "requested_at": AT,
    }))
}

async fn restore(State(s): S, Json(req): Json<Value>) -> Response {
    let mut s = s.lock().unwrap();
    let n = usize::from_str_radix(req["commit"].as_str().unwrap(), 16).unwrap();
    let old = s.versions[n - 1].clone();
    s.versions.push(old);
    let draft = json!({ "commit": commit(s.versions.len()), "saved_at": AT, "ahead_of_latest_release": true });
    ok(json!({ "draft": draft, "restored_from": commit(n) }))
}

async fn create(State(s): S, Json(req): Json<Value>) -> Response {
    let mut s = s.lock().unwrap();
    s.creates.push(req["request_id"].as_str().unwrap().into());
    if std::mem::take(&mut s.lose_next_answer) {
        return (StatusCode::BAD_GATEWAY, "upstream closed").into_response();
    }
    ok(json!({ "app": app(false), "created": true, "draft_commit": commit(1) }))
}

async fn envs(State(s): S) -> Response {
    let s = s.lock().unwrap();
    let access = json!({ "directory": "ad", "required_groups": [], "request_url": "https://access.example.com/", "request_instructions": "Ask." });
    let envs = s.envs.iter().map(|(id, _)| {
        json!({ "id": id, "sbu": "fi", "name": id, "description": "Apps", "owners": [], "access": access })
    });
    ok(json!({ "envs": envs.collect::<Vec<_>>() }))
}

async fn env_check(State(s): S, UrlPath((sbu, name)): UrlPath<(String, String)>) -> Response {
    let id = format!("{sbu}/{name}");
    let allowed = s
        .lock()
        .unwrap()
        .envs
        .iter()
        .any(|(e, yes)| *e == id && *yes);
    ok(json!({
        "env_id": id, "allowed": allowed, "directory": "ad", "matched_groups": [],
        "missing_groups": [{ "id": "g1", "name": "sg-builders" }],
        "request_url": "https://access.example.com/", "request_instructions": "Ask.", "checked_at": AT,
    }))
}

/// Carol sees the review of release 2, which the status no longer lists.
async fn viewers() -> Response {
    ok(
        json!({ "app_id": APP_ID, "owner_upn": "alice@contoso.com", "access_revision": 1, "grants": [{
        "principal_kind": "user", "principal_id": "c", "display_name": "Carol Analyst",
        "scope": { "target": "review", "release": 2 }, "expires_at": AT,
        "granted_by_upn": "alice@contoso.com", "granted_at": AT }] }),
    )
}

async fn access(State(s): S, Json(req): Json<Value>) -> Response {
    let mut s = s.lock().unwrap();
    s.asked.push(format!(
        "access {} {} {}",
        req["scope"], req["add"], req["remove"]
    ));
    let adds = req["add"].as_array().is_some_and(|a| !a.is_empty());
    ok(json!({
        "access_revision": 2, "removed": [],
        "pending": adds.then(|| json!({ "confirmation": confirmation("grant") })),
    }))
}

async fn releases(State(s): S, Json(req): Json<Value>) -> Response {
    let mut s = s.lock().unwrap();
    s.asked
        .push(format!("release {}", req["commit"].as_str().unwrap()));
    ok(release(2, s.versions.len()))
}

async fn promote(State(s): S, UrlPath((_, n)): UrlPath<(String, u32)>) -> Response {
    s.lock().unwrap().asked.push(format!("promote {n}"));
    ok(json!({ "confirmation": confirmation("release") }))
}

struct Lab {
    url: String,
    server: Arc<Mutex<Server>>,
    dir: TempDir,
}

struct Out {
    code: i32,
    text: String,
}

impl Lab {
    async fn new() -> Self {
        let first = BTreeMap::from([
            ("AGENTS.md".to_string(), "# Guide\n".to_string()),
            (
                "backend/data.py".to_string(),
                "A = 1\nB = 2\nC = 3\nD = 4\n".to_string(),
            ),
        ]);
        let server = Arc::new(Mutex::new(Server {
            versions: vec![first],
            checks: json!([{ "name": "types", "state": "passed" }]),
            envs: vec![("fi/web", true), ("eq/web", false)],
            ..Server::default()
        }));
        let base = "/api/v1/apps/{app}";
        let router = Router::new()
            .route(
                "/api/v1/apps",
                post(create).get(|| async { ok(json!({ "apps": [app(false)] })) }),
            )
            .route(base, get(status))
            .route(&format!("{base}/source"), get(source))
            .route(&format!("{base}/save"), post(save))
            .route(&format!("{base}/restore"), post(restore))
            .route(&format!("{base}/preview"), get(preview).post(preview))
            .route(
                &format!("{base}/preview/screenshot"),
                get(|State(s): S| async move {
                    let shown = commit(s.lock().unwrap().versions.len());
                    ok(json!({ "commit": shown, "png_b64": STANDARD.encode(b"PNG") }))
                }),
            )
            .route(&format!("{base}/access"), get(viewers).post(access))
            .route(&format!("{base}/releases"), post(releases))
            .route(
                &format!("{base}/releases/{{n}}"),
                get(
                    |State(s): S, UrlPath((_, n)): UrlPath<(String, u32)>| async move {
                        ok(release(n, s.lock().unwrap().versions.len()))
                    },
                ),
            )
            .route(&format!("{base}/releases/{{n}}/promote"), post(promote))
            .route("/api/v1/envs", get(envs))
            .route("/api/v1/envs/{sbu}/{name}/check", get(env_check))
            .with_state(server.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url,
            server,
            dir: TempDir::new().unwrap(),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    async fn run_at(&self, url: &str, cwd: &Path, args: &[&str]) -> Out {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-devbox"));
        cmd.current_dir(cwd)
            .env("AGENT_DEVBOX_STATE_DIR", self.path("state"))
            .env("AGENT_DEVBOX_DEV_USER", "alice@contoso.com")
            .env("AGENT_DEVBOX_URL", url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .args(args);
        let out = tokio::task::spawn_blocking(move || cmd.output().unwrap());
        let out = out.await.unwrap();
        Out {
            code: out.status.code().unwrap(),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }

    async fn run(&self, cwd: &str, args: &[&str]) -> Out {
        self.run_at(&self.url, &self.path(cwd), args).await
    }

    async fn done(&self, cwd: &str, args: &[&str]) -> String {
        let out = self.run(cwd, args).await;
        assert_eq!(out.code, 0, "{args:?}: {}", out.text);
        out.text
    }

    fn write(&self, rel: &str, text: &str) {
        std::fs::write(self.path(rel), text).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap()
    }

    fn saved(&self, path: &str) -> String {
        self.server.lock().unwrap().versions.last().unwrap()[path].clone()
    }

    fn versions(&self) -> usize {
        self.server.lock().unwrap().versions.len()
    }
}

#[tokio::test]
async fn create_change_and_push() {
    let lab = Lab::new().await;
    let made = lab
        .done("", &["create", "Tracker", "--purpose", "Track things"])
        .await;
    assert!(made.contains("only its owner can open it"), "{made}");
    assert_eq!(lab.read("tracker/reference/basis-ui.md"), "# Basis UI\n");
    assert!(!lab.path("state/pending-create.json").exists());

    lab.write("tracker/backend/data.py", "A = 9\n");
    lab.write("tracker/requirements.txt", "pandas\n");
    let status = lab.done("tracker", &["status"]).await;
    assert!(
        status.contains("not pushed yet: changed: backend/data.py"),
        "{status}"
    );
    // From a folder below, with no app named.
    let pushed = lab.done("tracker/backend", &["push", "-m", "Nine"]).await;
    for part in [
        "Saved. changed: backend/data.py",
        "left out: requirements.txt",
        "https://tracker-preview.review.example.com/",
        "checks: types ok",
        "look at the picture",
    ] {
        assert!(pushed.contains(part), "{part}: {pushed}");
    }
    assert_eq!(lab.saved("backend/data.py"), "A = 9\n");
    assert_eq!(lab.read("tracker/.adb/screenshot.png"), "PNG");
    let again = lab.done("tracker", &["push"]).await;
    assert!(again.contains("No file changed"), "{again}");
    assert_eq!(lab.versions(), 2);

    let inside = lab
        .run("tracker", &["create", "Other", "--purpose", "x"])
        .await;
    assert_eq!(inside.code, ExitCode::Usage.as_i32());
}

#[tokio::test]
async fn a_failed_check_is_saved_shown_and_not_called_done() {
    let lab = Lab::new().await;
    lab.done("", &["pull", "tracker"]).await;
    lab.server.lock().unwrap().checks =
        json!([{ "name": "types", "state": "failed", "detail": "data.tsx(3,1): no such name" }]);
    lab.write("tracker/backend/data.py", "A = 9\n");
    let out = lab.run("tracker", &["push"]).await;
    assert_eq!(out.code, ExitCode::CheckFailed.as_i32());
    for part in [
        "Saved.",
        "types FAILED",
        "data.tsx(3,1): no such name",
        "next: fix what failed",
    ] {
        assert!(out.text.contains(part), "{part}: {}", out.text);
    }
}

#[tokio::test]
async fn a_lost_answer_never_saves_or_creates_twice() {
    let lab = Lab::new().await;
    lab.server.lock().unwrap().lose_next_answer = true;
    let create = ["create", "Tracker", "--purpose", "Track things"];
    assert_ne!(lab.run("", &create).await.code, 0);
    lab.done("", &create).await;
    let ids = lab.server.lock().unwrap().creates.clone();
    assert_eq!(ids[0], ids[1]);

    // The same files again: the answer that was lost.
    lab.write("tracker/backend/data.py", "A = 2\n");
    lab.server.lock().unwrap().lose_next_answer = true;
    assert_ne!(lab.run("tracker", &["push"]).await.code, 0);
    lab.done("tracker", &["push"]).await;
    assert_eq!(lab.versions(), 2);

    // Changed again before the retry: both changes end up saved, once each.
    lab.write("tracker/backend/data.py", "A = 3\n");
    lab.server.lock().unwrap().lose_next_answer = true;
    assert_ne!(lab.run("tracker", &["push"]).await.code, 0);
    lab.write("tracker/backend/data.py", "A = 4\n");
    lab.done("tracker", &["push"]).await;
    assert_eq!(lab.versions(), 4);
    assert_eq!(lab.saved("backend/data.py"), "A = 4\n");

    // The server stopped before it stored anything, and the files changed since.
    lab.write("tracker/backend/data.py", "A = 5\n");
    lab.server.lock().unwrap().stop_next_save = true;
    assert_ne!(lab.run("tracker", &["push"]).await.code, 0);
    lab.write("tracker/backend/data.py", "A = 6\n");
    lab.done("tracker", &["push"]).await;
    assert_eq!(lab.versions(), 5);
    assert_eq!(lab.saved("backend/data.py"), "A = 6\n");
}

#[tokio::test]
async fn a_dry_run_also_names_what_would_be_left_out() {
    let lab = Lab::new().await;
    lab.done("", &["pull", "tracker"]).await;
    lab.write("tracker/backend/big.csv", &"x".repeat(600_000));
    lab.write("tracker/requirements.txt", "pandas\n");
    let text = lab.done("tracker", &["push", "--dry-run"]).await;
    for part in [
        "would NOT be saved: backend/big.csv",
        "left out: requirements.txt",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(lab.versions(), 1);
}

#[tokio::test]
async fn the_result_of_another_push_is_never_shown_as_this_one() {
    let lab = Lab::new().await;
    lab.done("", &["pull", "tracker"]).await;
    lab.server.lock().unwrap().overtaken = true;
    lab.write("tracker/backend/data.py", "A = 9\n");
    let out = lab.run("tracker", &["push"]).await;
    assert_eq!(out.code, ExitCode::Conflict.as_i32());
    assert!(out.text.contains("was NOT checked"), "{}", out.text);
    assert!(out.text.contains("next: run `agent-devbox pull`"));
    assert!(!out.text.contains("types ok") && !out.text.contains("picture"));
}

#[tokio::test]
async fn an_earlier_version_comes_back_into_the_folder_and_runs() {
    let lab = Lab::new().await;
    lab.done("", &["pull", "tracker", "--folder", "one"]).await;
    let first = lab.read("one/backend/data.py");
    lab.write("one/backend/data.py", "A = 10\n");
    let unpushed = lab.run("one", &["restore", &commit(1)]).await;
    assert_eq!(unpushed.code, ExitCode::Conflict.as_i32());
    lab.done("one", &["push"]).await;

    let text = lab.done("one", &["restore", &commit(1)]).await;
    for part in [
        "Went back to",
        "tracker-preview.review",
        "types ok",
        "next: look at the picture",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(lab.read("one/backend/data.py"), first);
    assert_eq!((lab.versions(), lab.saved("backend/data.py")), (3, first));
    // The folder is at the new version: nothing is left to push or to pull.
    assert!(lab.done("one", &["push"]).await.contains("No file changed"));
}

#[tokio::test]
async fn two_computers_work_on_one_app() {
    let lab = Lab::new().await;
    lab.done("", &["pull", "tracker", "--folder", "one"]).await;
    lab.done("", &["pull", "tracker", "--folder", "two"]).await;
    lab.write("one/backend/data.py", "A = 10\nB = 2\nC = 3\nD = 4\n");
    lab.done("one", &["push"]).await;

    lab.write("two/backend/data.py", "A = 1\nB = 2\nC = 3\nD = 40\n");
    let stale = lab.run("two", &["push"]).await;
    assert_eq!(stale.code, ExitCode::Conflict.as_i32());
    assert!(stale.text.contains("agent-devbox pull"), "{}", stale.text);
    lab.done("two", &["pull"]).await;
    lab.done("two", &["push"]).await;
    assert_eq!(
        lab.saved("backend/data.py"),
        "A = 10\nB = 2\nC = 3\nD = 40\n"
    );

    // The same line on both: marked, refused until settled, then pushed.
    lab.done("one", &["pull"]).await;
    lab.write("one/backend/data.py", "A = 11\nB = 2\nC = 3\nD = 40\n");
    lab.done("one", &["push"]).await;
    lab.write("two/backend/data.py", "A = 12\nB = 2\nC = 3\nD = 40\n");
    let conflict = lab.run("two", &["pull"]).await;
    assert_eq!(conflict.code, ExitCode::Conflict.as_i32());
    assert!(
        conflict
            .text
            .contains("changed in both places: backend/data.py"),
        "{}",
        conflict.text
    );
    let before = lab.versions();
    assert_eq!(
        lab.run("two", &["push"]).await.code,
        ExitCode::Conflict.as_i32()
    );
    assert_eq!(lab.versions(), before);
    lab.write("two/backend/data.py", "A = 12\nB = 2\nC = 3\nD = 40\n");
    lab.done("two", &["push"]).await;
    assert!(lab.saved("backend/data.py").starts_with("A = 12\n"));
}

#[tokio::test]
async fn sharing_and_publishing_only_ask() {
    let lab = Lab::new().await;
    lab.done("", &["pull", "tracker"]).await;
    lab.write("tracker/backend/data.py", "A = 9\n");
    for args in [&["share", "bob@contoso.com"][..], &["publish"]] {
        let early = lab.run("tracker", args).await;
        assert_eq!(early.code, ExitCode::Conflict.as_i32(), "{}", early.text);
        assert!(early.text.contains("not pushed"), "{}", early.text);
    }
    lab.done("tracker", &["push"]).await;
    let share = lab.done("tracker", &["share", "bob@contoso.com"]).await;
    assert!(
        share.contains("bob@contoso.com can NOT open it yet"),
        "{share}"
    );
    assert!(share.contains("/portal/confirm/cf-1"), "{share}");
    let publish = lab.done("tracker", &["publish"]).await;
    assert!(publish.contains("NOT published yet"), "{publish}");

    lab.server.lock().unwrap().live = true;
    let share = lab.done("tracker", &["share", "bob@contoso.com"]).await;
    assert!(
        share.contains("not published, so these people will not see them"),
        "{share}"
    );
    let asked = lab.server.lock().unwrap().asked.join("\n");
    let bob = "[\"bob@contoso.com\"]";
    let expected = [
        format!("release {}", commit(2)),
        format!("access {{\"release\":2,\"target\":\"review\"}} {bob} []"),
        format!("release {}", commit(2)),
        "promote 2".to_string(),
        format!("access {{\"target\":\"prod\"}} {bob} []"),
    ];
    assert_eq!(asked, expected.join("\n"));
}

#[tokio::test]
async fn removing_someone_reaches_every_copy() {
    let lab = Lab::new().await;
    lab.done("", &["pull", "tracker"]).await;
    let status = lab.done("tracker", &["status"]).await;
    assert!(
        status.contains("Carol Analyst can open the review copy of release 2 until"),
        "{status}"
    );
    lab.done("tracker", &["unshare", "carol@contoso.com"]).await;
    let asked = lab.server.lock().unwrap().asked.join("\n");
    let carol = "[\"carol@contoso.com\"]";
    let expected = [
        format!("access {{\"target\":\"prod\"}} [] {carol}"),
        format!("access {{\"release\":2,\"target\":\"review\"}} [] {carol}"),
    ];
    assert_eq!(asked, expected.join("\n"));
}

#[tokio::test]
async fn it_says_what_is_missing() {
    let lab = Lab::new().await;
    for (args, says) in [
        (&["push"][..], "not an app's folder"),
        (&["status"], "which app?"),
    ] {
        let out = lab.run("", args).await;
        assert_eq!(out.code, ExitCode::Usage.as_i32());
        assert!(out.text.contains(says), "{}", out.text);
    }
    // Words from the name find the app when only one has them.
    lab.done("", &["status", "The Tracker"]).await;

    lab.server.lock().unwrap().envs = vec![("fi/web", true), ("eq/web", true)];
    let both = lab.run("", &["create", "T", "--purpose", "x"]).await;
    assert!(both.text.contains("--env"), "{}", both.text);
    lab.server.lock().unwrap().envs = vec![("fi/web", false)];
    let none = lab.run("", &["create", "T", "--purpose", "x"]).await;
    assert_eq!(none.code, ExitCode::SetupOrAccess.as_i32());
    assert!(
        none.text.contains("https://access.example.com/"),
        "{}",
        none.text
    );
    assert!(lab.server.lock().unwrap().creates.is_empty());

    // A folder does not decide where this computer signs in.
    lab.done("", &["pull", "tracker"]).await;
    let other = lab
        .run_at("http://127.0.0.1:9/", &lab.path("tracker"), &["push"])
        .await;
    assert!(
        other.text.contains("belongs to an app on"),
        "{}",
        other.text
    );
}
