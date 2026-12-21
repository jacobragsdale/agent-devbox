//! Managed applications end to end, in process: a PostgreSQL database per test, memory
//! runtime, memory source host and dev auth.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_devbox_protocol::{
    reasons, AppCreateResponse, AppHistoryResponse, AppListResponse, AppOpenResponse,
    AppRestoreResponse, AppStatus, Catalog, DiskState, Envelope, HeldListResponse, PodAppContext,
    RejectedFile, SaveRequest, SaveResponse, SaveStatus, SourceFile, SourceSnapshot,
    WorkspaceDeleteResponse, WorkspaceUpResponse, WorkspaceView, DRAFT_BRANCH,
    EDITOR_SESSION_HEADER,
};
use agent_devbox_server::api_routes::{api_router, ApiState};
use agent_devbox_server::apps::save::{save_for_workspace, SaveStep};
use agent_devbox_server::apps::templates::TemplateSet;
use agent_devbox_server::apps::{AppSettings, AppStore, EditorSessionRecord};
use agent_devbox_server::auth::{
    verify_token, CachedDirectoryClient, StaticDevDirectory, TicketClaims, DEV_BOB_PRINCIPAL_ID,
    DEV_BOB_UPN, DEV_CAROL_UPN, DEV_DANA_UPN, DEV_GROUP_ADMIN_ID, DEV_GROUP_FI_ID, TUNNEL_TICKET,
};
use agent_devbox_server::reconciler::{reconcile_once, revocation_sweep_once};
use agent_devbox_server::runtime::{MemoryRuntime, RuntimeCall};
use agent_devbox_server::skills::SkillCache;
use agent_devbox_server::ssh_ca::{generate_host_keypair, SshCa};
use agent_devbox_server::store::Store;
use agent_devbox_source::{MemoryHost, SourceHost};
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use chrono::Utc;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tower::ServiceExt;

const JWT: &str = "test-jwt-secret-0123456789abcdef";
const TICKET: &str = "test-ticket-secret-0123456789abcdef";
const INTERNAL: &str = "test-internal-secret-abcdef0123456789";
const ENV: &str = "fi/python-data";

fn catalog() -> Catalog {
    Catalog::from_toml_str(
        r#"
[[env]]
id = "fi/python-data"
sbu = "fi"
namespace = "adb-sbu-fi"
name = "Fixed Income Python Data"
description = "Python 3.12 with uv."
image = "contoso.azurecr.io/devbox-envs/fi-python@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
owners = ["fi-platform@contoso.com"]

[env.access]
directory = "ad"
required_groups = [{ id = "11111111-1111-1111-1111-111111111111", name = "sg-fi-dev-data" }]
request_url = "https://access.contoso.internal/request/sg-fi-dev-data"
request_instructions = "Request sg-fi-dev-data."

[env.data]
tier = "api"
classification = "internal_dev"
read_only = true
owner = "fi-data@contoso.com"
attestation = "Read-only FI dev dataset catalog."

[env.runtime]
cpu = "2"
memory = "4Gi"
disk_gb = 20
default_lease_minutes = 120
max_lease_minutes = 480
"#,
    )
    .expect("valid catalog")
}

fn fixture_templates() -> TemplateSet {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/templates");
    TemplateSet::load(&dir).expect("fixture templates load")
}

/// Shared records. A second `Lab` over the same parts is a restarted API process.
#[derive(Clone)]
struct Parts {
    store: Store,
    apps: AppStore,
    host: MemoryHost,
    runtime: Arc<MemoryRuntime>,
    dev_dir: Arc<StaticDevDirectory>,
    templates: Arc<TemplateSet>,
}

impl Parts {
    async fn new(templates: TemplateSet) -> Self {
        let db = common::db().await;
        Self {
            store: db.store,
            apps: db.apps,
            host: MemoryHost::new(),
            runtime: Arc::new(MemoryRuntime::new()),
            dev_dir: Arc::new(StaticDevDirectory::seeded()),
            templates: Arc::new(templates),
        }
    }
}

struct Lab {
    parts: Parts,
    state: ApiState,
    router: Router,
}

impl Lab {
    async fn new() -> Self {
        Self::over(Parts::new(fixture_templates()).await)
    }

    fn over(parts: Parts) -> Self {
        let state = ApiState {
            catalog: Arc::new(catalog()),
            store: parts.store.clone(),
            directory: Arc::new(CachedDirectoryClient::with_default_ttl(
                parts.dev_dir.clone(),
            )),
            runtime: parts.runtime.clone(),
            ssh_ca: Arc::new(SshCa::generate().unwrap()),
            skills: Arc::new(SkillCache::new(None)),
            jwt_secret: JWT.into(),
            ticket_secret: TICKET.into(),
            internal_secret: INTERNAL.into(),
            dev_auth: true,
            tunnel_public_ws_url: "ws://127.0.0.1:9/api/v1/tunnel/ws".into(),
            tunnel_internal_url: "http://127.0.0.1:9".into(),
            max_running_per_user: 2,
            max_total_per_user: 5,
            heartbeat_extension_minutes: 30,
            http_client: reqwest::Client::new(),
            apps: parts.apps.clone(),
            source: Arc::new(parts.host.clone()),
            templates: parts.templates.clone(),
            app_settings: AppSettings {
                admin_group: Some(DEV_GROUP_ADMIN_ID.into()),
                ..AppSettings::default()
            },
        };
        let router = api_router(state.clone());
        Self {
            parts,
            state,
            router,
        }
    }

    /// The same records served by a new process.
    fn restarted(&self) -> Self {
        Self::over(self.parts.clone())
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let body = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        let resp = self
            .router
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 64 * 1024 * 1024).await.unwrap();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
        (status, value)
    }

    async fn user(
        &self,
        method: &str,
        uri: &str,
        user: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.send(method, uri, &[("x-dev-user", user)], body).await
    }

    async fn pod(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let auth = format!("Bearer {token}");
        self.send(method, uri, &[("authorization", auth.as_str())], body)
            .await
    }

    async fn create(&self, request_id: &str, name: &str) -> AppCreateResponse {
        let (st, v) = self
            .user(
                "POST",
                "/api/v1/apps",
                DEV_BOB_UPN,
                Some(json!({
                    "request_id": request_id,
                    "name": name,
                    "purpose": "Track \"milestones\" for the ops team",
                    "env_id": ENV,
                    "template": "mini",
                })),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        ok(v)
    }

    async fn open(&self, slug: &str, body: Value) -> (StatusCode, Value) {
        self.user(
            "POST",
            &format!("/api/v1/apps/{slug}/open"),
            DEV_BOB_UPN,
            Some(body),
        )
        .await
    }

    async fn open_ok(&self, slug: &str, body: Value) -> AppOpenResponse {
        let (st, v) = self.open(slug, body).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        ok(v)
    }

    async fn status(&self, slug: &str) -> AppStatus {
        let (st, v) = self
            .user("GET", &format!("/api/v1/apps/{slug}"), DEV_BOB_UPN, None)
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        ok(v)
    }

    async fn pod_token(&self, workspace_id: &str) -> String {
        self.parts
            .runtime
            .get_state(workspace_id)
            .await
            .expect("runtime state")
            .workspace_token
    }

    async fn snapshot(&self, token: &str) -> SourceSnapshot {
        let (st, v) = self.pod("GET", "/api/v1/pod/app/source", token, None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        ok(v)
    }

    async fn save(&self, token: &str, req: &SaveRequest) -> (StatusCode, Value) {
        self.pod(
            "POST",
            "/api/v1/pod/app/save",
            token,
            Some(serde_json::to_value(req).unwrap()),
        )
        .await
    }

    async fn repo_id(&self, app_id: &str) -> u64 {
        self.parts
            .apps
            .get_app(app_id)
            .await
            .unwrap()
            .unwrap()
            .repo_id
    }
}

fn ok<T: DeserializeOwned>(v: Value) -> T {
    match serde_json::from_value::<Envelope<T>>(v.clone()).expect("envelope") {
        Envelope::Ok { data, .. } => data,
        Envelope::Err { error, .. } => panic!("unexpected error {error:?} in {v}"),
    }
}

fn file(path: &str, text: &str) -> SourceFile {
    SourceFile {
        path: path.into(),
        executable: false,
        content_b64: base64::engine::general_purpose::STANDARD.encode(text.as_bytes()),
    }
}

fn text_of(snapshot: &SourceSnapshot, path: &str) -> Option<String> {
    snapshot.files.iter().find(|f| f.path == path).map(|f| {
        String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(&f.content_b64)
                .unwrap(),
        )
        .unwrap()
    })
}

/// The snapshot's files with `changes` applied (`None` deletes).
fn edited(snapshot: &SourceSnapshot, changes: &[(&str, Option<&str>)]) -> Vec<SourceFile> {
    let mut files: Vec<SourceFile> = snapshot
        .files
        .iter()
        .filter(|f| !changes.iter().any(|(p, _)| *p == f.path))
        .cloned()
        .collect();
    for (path, content) in changes {
        if let Some(text) = content {
            files.push(file(path, text));
        }
    }
    files
}

fn save_req(request_id: &str, parent: &str, files: Vec<SourceFile>) -> SaveRequest {
    SaveRequest {
        request_id: request_id.into(),
        message: Some(format!("save {request_id}")),
        expected_parent: parent.into(),
        files,
        skipped: Vec::new(),
    }
}

/// A line the secret scanner flags, built at run time so no token appears in source.
fn credential_line() -> String {
    format!(
        "token = '{}{}'\n",
        "gh",
        format_args!("p_{}", "a".repeat(36))
    )
}

#[tokio::test]
async fn create_is_idempotent_renders_the_template_and_hides_the_app_from_others() {
    let lab = Lab::new().await;
    let first = lab.create("create-1", "Ops Milestones").await;
    assert!(first.created);
    assert_eq!(first.app.slug, "ops-milestones");
    assert_eq!(first.app.template, "mini");
    assert_eq!(first.app.template_version, "1.0.0");
    let again = lab.create("create-1", "Something Else").await;
    assert!(!again.created);
    assert_eq!(again.app.id, first.app.id);
    assert_eq!(again.draft_commit, first.draft_commit);

    let repos = lab.parts.host.list_app_repos().await.unwrap();
    assert_eq!(repos.len(), 1);
    let repo_id = repos[0].id;
    assert_eq!(lab.parts.host.commit_count(repo_id), 1);
    assert_eq!(lab.parts.host.call_counts().0, 1);
    assert_eq!(
        lab.parts
            .host
            .read_ref(repo_id, DRAFT_BRANCH)
            .await
            .unwrap(),
        Some(first.draft_commit.clone())
    );
    // Placeholders are filled, frozen files are byte-identical to the template.
    let brief = lab
        .parts
        .host
        .read_file(repo_id, &first.draft_commit, "PROJECT.md")
        .await
        .unwrap()
        .unwrap();
    let brief = String::from_utf8(brief).unwrap();
    assert!(brief.starts_with("# Ops Milestones\n"), "{brief}");
    assert!(brief.contains("`ops-milestones`"));
    let lock = lab
        .parts
        .host
        .read_file(repo_id, &first.draft_commit, "deps.lock")
        .await
        .unwrap()
        .unwrap();
    assert!(String::from_utf8(lock).unwrap().contains("{{app_name}}"));
    let manifest = lab
        .parts
        .host
        .read_file(repo_id, &first.draft_commit, "devbox.toml")
        .await
        .unwrap()
        .unwrap();
    let manifest: toml::Value = toml::from_str(&String::from_utf8(manifest).unwrap()).unwrap();
    assert_eq!(manifest["title"].as_str(), Some("Ops Milestones"));

    // Slugs are unique and never reused; a derived one gets a suffix.
    let second = lab.create("create-2", "Ops Milestones").await;
    assert_eq!(second.app.slug, "ops-milestones-2");
    let (st, v) = lab
        .user(
            "POST",
            "/api/v1/apps",
            DEV_BOB_UPN,
            Some(json!({ "request_id": "create-3", "name": "X", "purpose": "", "env_id": ENV, "template": "mini", "slug": "ops-milestones" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");

    // Only the owner sees the app.
    for path in [
        format!("/api/v1/apps/{}", first.app.slug),
        format!("/api/v1/apps/{}", first.app.id),
        format!("/api/v1/apps/{}/history", first.app.id),
    ] {
        let (st, v) = lab.user("GET", &path, DEV_CAROL_UPN, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{path}: {v}");
        assert_eq!(v["error"]["code"], "not_found");
    }
    let (st, v) = lab
        .user(
            "POST",
            &format!("/api/v1/apps/{}/open", first.app.id),
            DEV_CAROL_UPN,
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    let (_, v) = lab.user("GET", "/api/v1/apps", DEV_CAROL_UPN, None).await;
    assert!(ok::<AppListResponse>(v).apps.is_empty());

    let (_, v) = lab
        .user("GET", "/api/v1/apps?q=MILEST", DEV_BOB_UPN, None)
        .await;
    assert_eq!(ok::<AppListResponse>(v).apps.len(), 2);
    let (_, v) = lab
        .user("GET", "/api/v1/apps?q=ops%20team", DEV_BOB_UPN, None)
        .await;
    assert_eq!(ok::<AppListResponse>(v).apps.len(), 2);
    let (_, v) = lab
        .user("GET", "/api/v1/apps?q=nope", DEV_BOB_UPN, None)
        .await;
    assert!(ok::<AppListResponse>(v).apps.is_empty());

    let status = lab.status(&first.app.slug).await;
    assert_eq!(status.draft.commit, first.draft_commit);
    assert!(status.workspace.is_none());
    assert!(status.brief.unwrap().contains("Track \"milestones\""));
    assert!(status.summary.contains("Ops Milestones"));
    assert!(status.next_action.contains("`app_open`"));
    assert!(lab
        .parts
        .store
        .list_audit_events(50)
        .await
        .unwrap()
        .iter()
        .any(|e| e.action == "app.create" && e.allowed));
}

#[tokio::test]
async fn create_without_templates_is_setup_required() {
    let lab = Lab::over(Parts::new(TemplateSet::empty("no templates here")).await);
    let (st, v) = lab
        .user(
            "POST",
            "/api/v1/apps",
            DEV_BOB_UPN,
            Some(json!({ "request_id": "r", "name": "A", "purpose": "", "env_id": ENV })),
        )
        .await;
    assert_eq!(st, StatusCode::PRECONDITION_FAILED, "{v}");
    assert_eq!(v["error"]["code"], "setup_required");
    // Carol lacks the environment's group and is refused before any reservation.
    let (st, _) = lab
        .user(
            "POST",
            "/api/v1/apps",
            DEV_CAROL_UPN,
            Some(json!({ "request_id": "r", "name": "A", "purpose": "", "env_id": ENV })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_save_that_dies_after_the_ref_moved_is_completed_by_the_retry_with_one_commit() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Crash Drill").await;
    let open = lab.open_ok("crash-drill", json!({})).await;
    assert!(open.workspace_created);
    assert_eq!(open.workspace.app_id.as_deref(), Some(app.app.id.as_str()));
    let token = lab.pod_token(&open.workspace.id).await;
    let base = lab.snapshot(&token).await;
    assert_eq!(base.commit, app.draft_commit);
    let repo_id = lab.repo_id(&app.app.id).await;

    // Crash right after `draft` moved, before the database write.
    let req = save_req(
        "save-1",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'v2'\n"))]),
    );
    let ws = lab
        .parts
        .store
        .get_workspace_by_id(&open.workspace.id)
        .await
        .unwrap()
        .unwrap();
    let crash = |step: SaveStep| step == SaveStep::RefAdvanced;
    assert!(save_for_workspace(&lab.state, &ws, req.clone(), &crash)
        .await
        .is_err());
    let moved = lab
        .parts
        .host
        .read_ref(repo_id, DRAFT_BRANCH)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(moved, base.commit);
    assert_eq!(
        lab.parts
            .apps
            .get_app(&app.app.id)
            .await
            .unwrap()
            .unwrap()
            .draft
            .commit,
        base.commit,
        "the database write never happened"
    );
    assert_eq!(lab.parts.host.commit_count(repo_id), 2);
    drop(lab.state.clone());

    // A new process retries the same request.
    let restarted = lab.restarted();
    let (st, v) = restarted.save(&token, &req).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let saved: SaveResponse = ok(v);
    assert_eq!(saved.status, SaveStatus::Saved);
    assert_eq!(saved.commit, moved);
    assert_eq!(saved.parent, base.commit);
    assert_eq!(
        restarted.parts.host.commit_count(repo_id),
        2,
        "exactly one new commit"
    );
    assert_eq!(
        restarted.parts.host.call_counts().0,
        2,
        "no commit was rebuilt"
    );
    let status = restarted.status("crash-drill").await;
    assert_eq!(status.draft.commit, moved);
    assert_eq!(status.disk_state, Some(DiskState::Clean));
    // A replay of the finished request answers the same.
    let (_, v) = restarted.save(&token, &req).await;
    assert_eq!(ok::<SaveResponse>(v), saved);

    // Crash before the commit existed: the retry creates it once, with the saved timestamp.
    let after = restarted.snapshot(&token).await;
    assert_eq!(after.commit, moved);
    let req2 = save_req(
        "save-2",
        &after.commit,
        edited(&after, &[("app/extra.py", Some("X = 1\n"))]),
    );
    let early = |step: SaveStep| step == SaveStep::OperationBegun;
    assert!(
        save_for_workspace(&restarted.state, &ws, req2.clone(), &early)
            .await
            .is_err()
    );
    assert_eq!(restarted.parts.host.commit_count(repo_id), 2);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let again = restarted.restarted();
    let (st, v) = again.save(&token, &req2).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let saved2: SaveResponse = ok(v);
    assert_eq!(saved2.parent, moved);
    assert_eq!(again.parts.host.commit_count(repo_id), 3);
    let op = again
        .parts
        .apps
        .get_operation(DEV_BOB_PRINCIPAL_ID, "app.save", "save-2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        op.input["timestamp"],
        serde_json::to_value(saved2.saved_at).unwrap(),
        "the commit uses the persisted timestamp, not the retry's clock"
    );

    // A save from a stale parent is refused and moves nothing.
    let stale = save_req(
        "save-3",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'stale'\n"))]),
    );
    let (st, v) = again.save(&token, &stale).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::SAVE_PARENT_MISMATCH
    );
    assert_eq!(v["error"]["details"]["actual"], saved2.commit);
    assert_eq!(again.parts.host.commit_count(repo_id), 3);

    // The same request ID with a different tree is refused instead of making another commit.
    let reused = save_req(
        "save-2",
        &moved,
        edited(&after, &[("app/extra.py", Some("X = 2\n"))]),
    );
    let (st, v) = again.save(&token, &reused).await;
    assert_eq!(
        st,
        StatusCode::OK,
        "a finished request replays its answer: {v}"
    );
    assert_eq!(ok::<SaveResponse>(v).commit, saved2.commit);

    // Unchanged tree: no commit.
    let head = again.snapshot(&token).await;
    let same = save_req("save-4", &head.commit, head.files.clone());
    let (st, v) = again.save(&token, &same).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(ok::<SaveResponse>(v).status, SaveStatus::Unchanged);
    assert_eq!(again.parts.host.commit_count(repo_id), 3);
}

#[tokio::test]
async fn an_interrupted_save_is_completed_by_status_alone() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Status Heals").await;
    let open = lab.open_ok("status-heals", json!({})).await;
    let token = lab.pod_token(&open.workspace.id).await;
    let base = lab.snapshot(&token).await;
    let ws = lab
        .parts
        .store
        .get_workspace_by_id(&open.workspace.id)
        .await
        .unwrap()
        .unwrap();
    let req = save_req(
        "s",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'healed'\n"))]),
    );
    let crash = |step: SaveStep| step == SaveStep::RefAdvanced;
    assert!(save_for_workspace(&lab.state, &ws, req, &crash)
        .await
        .is_err());
    let repo_id = lab.repo_id(&app.app.id).await;
    let head = lab
        .parts
        .host
        .read_ref(repo_id, DRAFT_BRANCH)
        .await
        .unwrap()
        .unwrap();
    let status = lab.restarted().status("status-heals").await;
    assert_eq!(status.draft.commit, head);
    assert!(lab
        .parts
        .apps
        .list_pending_operations(&app.app.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn frozen_files_refuse_the_save_and_suspect_files_keep_their_saved_version() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Guarded").await;
    let open = lab.open_ok("guarded", json!({})).await;
    let token = lab.pod_token(&open.workspace.id).await;
    let base = lab.snapshot(&token).await;
    let repo_id = lab.repo_id(&app.app.id).await;

    // The pod context carries the frozen list.
    let (_, v) = lab.pod("GET", "/api/v1/pod/app", &token, None).await;
    let ctx: PodAppContext = ok(v);
    assert_eq!(ctx.frozen_files.len(), 1);
    assert_eq!(ctx.frozen_files[0].path, "deps.lock");
    assert_eq!(ctx.draft_commit, base.commit);
    assert_eq!(ctx.draft_tree_digest, base.tree_digest);

    let frozen = save_req(
        "f",
        &base.commit,
        edited(&base, &[("deps.lock", Some("example-dep==2.0.0\n"))]),
    );
    let (st, v) = lab.save(&token, &frozen).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["code"], "conflict");
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::DEPENDENCIES_FROZEN
    );
    assert_eq!(v["error"]["details"]["files"][0]["path"], "deps.lock");
    assert_eq!(lab.status("guarded").await.draft.commit, base.commit);
    assert_eq!(lab.parts.host.commit_count(repo_id), 1);

    // A credential in an existing file keeps the saved version; in a new file, the file is
    // left out; a workflow file never reaches the host; everything else is saved.
    let secret = credential_line();
    let original_main = text_of(&base, "app/main.py").unwrap();
    let partial = save_req(
        "p",
        &base.commit,
        edited(
            &base,
            &[
                ("app/main.py", Some(&format!("TITLE = 'new'\n{secret}"))),
                ("app/creds.py", Some(&secret)),
                ("app/report.py", Some("REPORT = True\n")),
                (".github/workflows/x.yml", Some("on: push\n")),
            ],
        ),
    );
    let (st, v) = lab.save(&token, &partial).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let saved: SaveResponse = ok(v);
    assert_eq!(saved.status, SaveStatus::SavedPartial);
    let rejected: Vec<(&str, &str)> = saved
        .rejected
        .iter()
        .map(|r| (r.path.as_str(), r.reason.as_str()))
        .collect();
    assert!(rejected.contains(&("app/main.py", reasons::FILE_SECRET)));
    assert!(rejected.contains(&("app/creds.py", reasons::FILE_SECRET)));
    assert!(rejected.contains(&(".github/workflows/x.yml", reasons::FILE_WORKFLOW)));
    let read = |path: &'static str| {
        let host = lab.parts.host.clone();
        let commit = saved.commit.clone();
        async move {
            host.read_file(repo_id, &commit, path)
                .await
                .unwrap()
                .map(|b| String::from_utf8(b).unwrap())
        }
    };
    assert_eq!(
        read("app/main.py").await.as_deref(),
        Some(original_main.as_str())
    );
    assert_eq!(read("app/creds.py").await, None);
    assert_eq!(read(".github/workflows/x.yml").await, None);
    assert_eq!(
        read("app/report.py").await.as_deref(),
        Some("REPORT = True\n")
    );
    let tree = lab
        .parts
        .host
        .read_tree(repo_id, &saved.commit)
        .await
        .unwrap();
    assert!(tree.iter().all(|e| !e.path.starts_with(".github")));
    let status = lab.status("guarded").await;
    assert_eq!(status.draft.commit, saved.commit);
    assert_eq!(status.disk_state, Some(DiskState::Dirty));

    // With the template version gone, the frozen files come from the app's first commit.
    let without = Lab::over(Parts {
        templates: Arc::new(TemplateSet::empty("templates removed")),
        ..lab.parts.clone()
    });
    let (st, v) = without.pod("GET", "/api/v1/pod/app", &token, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(ok::<PodAppContext>(v).frozen_files, ctx.frozen_files);
    let head = without.snapshot(&token).await;
    let frozen = save_req("f2", &head.commit, edited(&head, &[("deps.lock", None)]));
    let (st, v) = without.save(&token, &frozen).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::DEPENDENCIES_FROZEN
    );
}

fn not_sent(path: &str) -> RejectedFile {
    RejectedFile {
        path: path.into(),
        reason: reasons::FILE_TOO_LARGE.into(),
        detail: "600000 bytes".into(),
        line: None,
    }
}

#[tokio::test]
async fn a_crashed_save_with_skipped_and_rejected_files_completes_with_one_commit() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Resumer").await;
    let open = lab.open_ok("resumer", json!({})).await;
    let token = lab.pod_token(&open.workspace.id).await;
    let repo_id = lab.repo_id(&app.app.id).await;
    let base = lab.snapshot(&token).await;
    let first = save_req(
        "s1",
        &base.commit,
        edited(&base, &[("data/big.csv", Some("a,b\n"))]),
    );
    let (st, v) = lab.save(&token, &first).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let head = lab.snapshot(&token).await;
    let commits = lab.parts.host.commit_count(repo_id);

    // big.csv is over the limit and not sent; the workflow file is refused.
    let mut req = save_req(
        "s2",
        &head.commit,
        edited(
            &head,
            &[
                ("data/big.csv", None),
                ("app/report.py", Some("R = 1\n")),
                (".github/workflows/x.yml", Some("on: push\n")),
            ],
        ),
    );
    req.skipped = vec![not_sent("data/big.csv")];
    let ws = lab
        .parts
        .store
        .get_workspace_by_id(&open.workspace.id)
        .await
        .unwrap()
        .unwrap();
    // The process dies after the row is written, before the commit exists.
    let early = |step: SaveStep| step == SaveStep::OperationBegun;
    assert!(save_for_workspace(&lab.state, &ws, req.clone(), &early)
        .await
        .is_err());
    assert_eq!(lab.parts.host.commit_count(repo_id), commits);
    let op = lab
        .parts
        .apps
        .get_operation(DEV_BOB_PRINCIPAL_ID, "app.save", "s2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.input["skipped"][0]["path"], "data/big.csv");

    // The retry rebuilds the same tree, kept versions included, and commits it once.
    let restarted = lab.restarted();
    let (st, v) = restarted.save(&token, &req).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let saved: SaveResponse = ok(v);
    assert_eq!(saved.status, SaveStatus::SavedPartial);
    let mut rejected: Vec<(&str, &str)> = saved
        .rejected
        .iter()
        .map(|r| (r.path.as_str(), r.reason.as_str()))
        .collect();
    rejected.sort_unstable();
    assert_eq!(
        rejected,
        vec![
            (".github/workflows/x.yml", reasons::FILE_WORKFLOW),
            ("data/big.csv", reasons::FILE_TOO_LARGE),
        ]
    );
    assert_eq!(restarted.parts.host.commit_count(repo_id), commits + 1);
    assert_eq!(saved.tree_digest, op.input["tree_digest"]);
    let kept = restarted
        .parts
        .host
        .read_file(repo_id, &saved.commit, "data/big.csv")
        .await
        .unwrap();
    assert_eq!(kept.as_deref(), Some(&b"a,b\n"[..]));
    assert_eq!(restarted.status("resumer").await.draft.commit, saved.commit);
}

#[tokio::test]
async fn skipped_files_keep_their_saved_version_and_leave_the_save_partial() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Skipper").await;
    let open = lab.open_ok("skipper", json!({})).await;
    let token = lab.pod_token(&open.workspace.id).await;
    let repo_id = lab.repo_id(&app.app.id).await;
    let base = lab.snapshot(&token).await;

    let first = save_req(
        "s1",
        &base.commit,
        edited(&base, &[("data/big.csv", Some("a,b\n"))]),
    );
    let (st, v) = lab.save(&token, &first).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let head = lab.snapshot(&token).await;

    // big.csv grew past the limit and a new file is too large: neither is sent.
    let mut req = save_req(
        "s2",
        &head.commit,
        edited(
            &head,
            &[("data/big.csv", None), ("app/report.py", Some("R = 1\n"))],
        ),
    );
    req.skipped = vec![not_sent("data/big.csv"), not_sent("data/new.bin")];
    let (st, v) = lab.save(&token, &req).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let saved: SaveResponse = ok(v);
    assert_eq!(saved.status, SaveStatus::SavedPartial);
    let rejected: Vec<(&str, &str)> = saved
        .rejected
        .iter()
        .map(|r| (r.path.as_str(), r.reason.as_str()))
        .collect();
    assert_eq!(
        rejected,
        vec![
            ("data/big.csv", reasons::FILE_TOO_LARGE),
            ("data/new.bin", reasons::FILE_TOO_LARGE)
        ]
    );
    assert!(saved.rejected[0].detail.contains("600000"));
    let read = |path: &'static str, commit: String| {
        let host = lab.parts.host.clone();
        async move {
            host.read_file(repo_id, &commit, path)
                .await
                .unwrap()
                .map(|b| String::from_utf8(b).unwrap())
        }
    };
    assert_eq!(
        read("data/big.csv", saved.commit.clone()).await.as_deref(),
        Some("a,b\n")
    );
    assert_eq!(read("data/new.bin", saved.commit.clone()).await, None);
    assert_eq!(
        read("app/report.py", saved.commit.clone()).await.as_deref(),
        Some("R = 1\n")
    );
    assert_eq!(
        lab.status("skipper").await.disk_state,
        Some(DiskState::Dirty)
    );

    // Nothing else changed: no commit, but still partial and the disk still dirty.
    let after = lab.snapshot(&token).await;
    let mut again = save_req(
        "s3",
        &after.commit,
        edited(&after, &[("data/big.csv", None)]),
    );
    again.skipped = vec![not_sent("data/big.csv")];
    let (st, v) = lab.save(&token, &again).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let same: SaveResponse = ok(v);
    assert_eq!(same.status, SaveStatus::SavedPartial);
    assert_eq!(same.commit, after.commit);
    assert_eq!(
        lab.status("skipper").await.disk_state,
        Some(DiskState::Dirty)
    );

    // A skipped entry covers what is below it, so nothing there may also be sent.
    for (id, path) in [("b1", "app"), ("b2", "app/main.py")] {
        let mut req = save_req(id, &after.commit, after.files.clone());
        req.skipped = vec![not_sent(path)];
        let (st, v) = lab.save(&token, &req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    }
    // A folder replaced by a link keeps its saved files.
    let mut linked = save_req(
        "s4",
        &after.commit,
        edited(&after, &[("data/big.csv", None)]),
    );
    linked.skipped = vec![not_sent("data")];
    let (st, v) = lab.save(&token, &linked).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let same: SaveResponse = ok(v);
    assert_eq!(
        (same.status, same.commit),
        (SaveStatus::SavedPartial, after.commit.clone())
    );
    // A frozen file cannot be skipped.
    let mut frozen = save_req("f", &after.commit, edited(&after, &[("deps.lock", None)]));
    frozen.skipped = vec![not_sent("deps.lock")];
    let (st, v) = lab.save(&token, &frozen).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::DEPENDENCIES_FROZEN
    );
    assert_eq!(v["error"]["details"]["files"][0]["path"], "deps.lock");
    assert_eq!(lab.status("skipper").await.draft.commit, after.commit);

    // One source read or save in flight per app.
    let busy = agent_devbox_server::apps::io_lock::try_lock(&app.app.id).unwrap();
    let (st, v) = lab.pod("GET", "/api/v1/pod/app/source", &token, None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "app_busy");
    let (st, v) = lab.save(&token, &again).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    drop(busy);
    assert_eq!(lab.snapshot(&token).await.commit, after.commit);
}

#[tokio::test]
async fn saves_are_refused_while_the_frozen_files_are_unknown() {
    let lab = Lab::new().await;
    let made = lab.create("c", "Orphan").await;
    let open = lab.open_ok("orphan", json!({})).await;
    let token = lab.pod_token(&open.workspace.id).await;
    let base = lab.snapshot(&token).await;
    // What reconcile records for an app whose template this server lacks: a template
    // version that is not installed, and no frozen list.
    sqlx::query("UPDATE apps SET template_version = '9.9.9', frozen_paths = '[]' WHERE id = $1")
        .bind(&made.app.id)
        .execute(lab.parts.store.pool())
        .await
        .unwrap();
    let req = save_req(
        "s1",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'x'\n"))]),
    );
    let (st, v) = lab.save(&token, &req).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "template_unknown");
    assert_eq!(lab.status("orphan").await.draft.commit, base.commit);
}

#[tokio::test]
async fn one_writer_at_a_time_with_take_over_and_expiry() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Writers").await;
    let first = lab.open_ok("writers", json!({})).await;
    let s1 = first.editor_session.id.clone();
    let ws_id = first.workspace.id.clone();

    let (st, v) = lab.open("writers", json!({})).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::WRITER_SESSION_ACTIVE
    );
    assert_eq!(v["error"]["details"]["holder_upn"], DEV_BOB_UPN);

    let renewed = lab.open_ok("writers", json!({ "session_id": s1 })).await;
    assert_eq!(renewed.editor_session.id, s1);
    assert!(!renewed.workspace_created);
    assert_eq!(renewed.workspace.id, ws_id);

    let ticket = |session: Option<String>| {
        let lab = &lab;
        let ws_id = ws_id.clone();
        async move {
            let mut headers = vec![("x-dev-user", DEV_BOB_UPN.to_string())];
            if let Some(s) = session {
                headers.push((EDITOR_SESSION_HEADER, s));
            }
            let headers: Vec<(&str, &str)> =
                headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            lab.send(
                "POST",
                &format!("/api/v1/workspaces/{ws_id}/tunnel-ticket"),
                &headers,
                None,
            )
            .await
        }
    };
    let (st, v) = ticket(Some(s1.clone())).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // The ticket names the writer session it was issued to.
    let unused = v["data"]["ticket"].as_str().unwrap().to_string();
    let claims = verify_token::<TicketClaims>(TICKET, TUNNEL_TICKET, &unused).unwrap();
    assert_eq!(claims.body.editor_session.as_deref(), Some(s1.as_str()));
    // A chat that never held this app's session is told another one holds it.
    for other in [
        None,
        Some("es-0123456789abcdef-0123456789abcdef".to_string()),
    ] {
        let (st, v) = ticket(other).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(
            v["error"]["details"]["reason"],
            reasons::WRITER_SESSION_ACTIVE
        );
    }

    let taken = lab.open_ok("writers", json!({ "take_over": true })).await;
    let s2 = taken.editor_session.id.clone();
    assert_ne!(s2, s1);
    let (st, v) = ticket(Some(s1.clone())).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::WRITER_SESSION_REPLACED
    );
    assert_eq!(ticket(Some(s2.clone())).await.0, StatusCode::OK);
    // The replaced chat's next open (a CLI verb renews its stored session first) is told
    // it was replaced, not that someone else is editing.
    let (st, v) = lab.open("writers", json!({ "session_id": s1 })).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::WRITER_SESSION_REPLACED
    );
    // The relay checks the ticket's session before it connects: the unused ticket issued
    // to the replaced chat no longer connects; one for the live session does.
    let generation = claims.body.generation;
    let precheck = |session: &str| {
        let lab = &lab;
        let body = json!({
            "workspace_id": ws_id,
            "generation": generation,
            "connecting": true,
            "editor_session": session,
        });
        async move {
            let (st, v) = lab
                .send(
                    "POST",
                    "/internal/v1/tunnels/heartbeat",
                    &[("x-internal-secret", INTERNAL)],
                    Some(body),
                )
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v["data"]["active"].as_bool().unwrap()
        }
    };
    assert!(!precheck(&s1).await);
    assert!(precheck(&s2).await);
    let (_, user_pub) = generate_host_keypair().unwrap();
    let cert = |session: String| {
        let lab = &lab;
        let ws_id = ws_id.clone();
        let user_pub = user_pub.clone();
        async move {
            lab.send(
                "POST",
                &format!("/api/v1/workspaces/{ws_id}/ssh-cert"),
                &[
                    ("x-dev-user", DEV_BOB_UPN),
                    (EDITOR_SESSION_HEADER, &session),
                ],
                Some(json!({ "public_key": user_pub })),
            )
            .await
        }
    };
    assert_eq!(cert(s1.clone()).await.0, StatusCode::CONFLICT);
    assert_eq!(cert(s2.clone()).await.0, StatusCode::OK);

    // Expiry frees the session.
    let stored = lab.parts.apps.get_app(&app.app.id).await.unwrap().unwrap();
    let session = stored.editor_session.clone().unwrap();
    lab.parts
        .apps
        .set_editor_session(
            &app.app.id,
            Some(&session.id.clone()),
            Some(EditorSessionRecord {
                expires_at: Utc::now() - chrono::Duration::minutes(1),
                ..session
            }),
        )
        .await
        .unwrap();
    assert_eq!(ticket(Some(s2.clone())).await.0, StatusCode::CONFLICT);
    let fresh = lab.open_ok("writers", json!({})).await;
    assert_ne!(fresh.editor_session.id, s2);

    // Stop clears the session and keeps the disk.
    let (st, v) = lab
        .user("POST", "/api/v1/apps/writers/stop", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let stopped: AppStatus = ok(v);
    assert!(stopped.editor_session.is_none());
    assert_eq!(stopped.disk_state, Some(DiskState::Unknown));
    // Once stopped, a reported digest is ignored: only the running workspace can say its
    // disk matches the draft, and a clean disk may be disposed of.
    let draft_digest = lab
        .parts
        .apps
        .get_app(&app.app.id)
        .await
        .unwrap()
        .unwrap()
        .draft
        .tree_digest;
    let (st, v) = lab
        .user(
            "POST",
            "/api/v1/apps/writers/stop",
            DEV_BOB_UPN,
            Some(json!({ "tree_digest": draft_digest })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(ok::<AppStatus>(v).disk_state, Some(DiskState::Unknown));
    assert_eq!(
        lab.parts
            .runtime
            .get_state(&ws_id)
            .await
            .unwrap()
            .delete_calls,
        0
    );
    let reopened = lab.open_ok("writers", json!({})).await;
    assert_eq!(reopened.workspace.id, ws_id);
}

#[tokio::test]
async fn restore_appends_a_commit_with_the_old_tree() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Rewind").await;
    let open = lab.open_ok("rewind", json!({})).await;
    let token = lab.pod_token(&open.workspace.id).await;
    let base = lab.snapshot(&token).await;
    let req = save_req(
        "s1",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'changed'\n"))]),
    );
    let (_, v) = lab.save(&token, &req).await;
    let saved: SaveResponse = ok(v);

    let body = json!({ "request_id": "restore-1", "commit": base.commit });
    let (st, v) = lab
        .user(
            "POST",
            "/api/v1/apps/rewind/restore",
            DEV_BOB_UPN,
            Some(body.clone()),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let restored: AppRestoreResponse = ok(v);
    assert_eq!(restored.restored_from, base.commit);
    assert!(restored.workspace_sync_required);
    assert_ne!(restored.draft.commit, base.commit);
    let repo_id = lab.repo_id(&app.app.id).await;
    let tree = |c: String| {
        let host = lab.parts.host.clone();
        async move { host.read_tree(repo_id, &c).await.unwrap() }
    };
    assert_eq!(
        tree(restored.draft.commit.clone()).await,
        tree(base.commit.clone()).await
    );
    // Until the open workspace loads the new draft, status tells the agent to sync it.
    let status = lab.status("rewind").await;
    assert!(
        status.next_action.contains("`sync`"),
        "{}",
        status.next_action
    );
    let after = lab.snapshot(&token).await;
    assert_eq!(after.tree_digest, base.tree_digest);
    let status = lab.status("rewind").await;
    assert!(
        !status.next_action.contains("`sync`"),
        "{}",
        status.next_action
    );

    let (_, v) = lab
        .user(
            "GET",
            "/api/v1/apps/rewind/history?limit=10",
            DEV_BOB_UPN,
            None,
        )
        .await;
    let history: AppHistoryResponse = ok(v);
    let commits: Vec<&str> = history
        .checkpoints
        .iter()
        .map(|c| c.commit.as_str())
        .collect();
    assert_eq!(
        commits,
        vec![
            restored.draft.commit.as_str(),
            saved.commit.as_str(),
            base.commit.as_str()
        ]
    );
    assert_eq!(history.checkpoints[0].author_upn, DEV_BOB_UPN);

    // Retrying the restore makes no second commit.
    let (_, v) = lab
        .user(
            "POST",
            "/api/v1/apps/rewind/restore",
            DEV_BOB_UPN,
            Some(body),
        )
        .await;
    assert_eq!(
        ok::<AppRestoreResponse>(v).draft.commit,
        restored.draft.commit
    );
    assert_eq!(lab.parts.host.commit_count(repo_id), 3);

    // A commit outside the draft history is refused.
    let (st, _) = lab
        .user(
            "POST",
            "/api/v1/apps/rewind/restore",
            DEV_BOB_UPN,
            Some(json!({ "request_id": "restore-2", "commit": "0".repeat(40) })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_unclean_app_disk_is_held_out_of_quota_and_disposed_of_after_expiry() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Keeper").await;
    let open = lab.open_ok("keeper", json!({})).await;
    let first_ws = open.workspace.id.clone();

    // Deleting a running app workspace stops it with no report: held, not deleted.
    let (st, v) = lab
        .user("DELETE", "/api/v1/workspaces/keeper", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let held: WorkspaceDeleteResponse = ok(v);
    assert!(!held.deleted);
    let held_until = held.held_until.expect("held_until");
    assert!(held_until > Utc::now() + chrono::Duration::days(13));
    assert!(held.held_reason.is_some());
    assert_eq!(
        lab.parts
            .runtime
            .get_state(&first_ws)
            .await
            .unwrap()
            .delete_calls,
        0
    );
    let (st, v) = lab
        .user(
            "DELETE",
            &format!("/api/v1/workspaces/{first_ws}"),
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["details"]["reason"], reasons::WORKSPACE_HELD);

    let status = lab.status("keeper").await;
    assert!(status.workspace.is_none());
    assert_eq!(status.held.len(), 1);
    assert_eq!(status.held[0].workspace_id, first_ws);
    assert_eq!(status.held[0].held_until, held_until);
    assert_eq!(status.held[0].disk_state, DiskState::Unknown);
    let (_, v) = lab
        .user(
            "GET",
            &format!("/api/v1/workspaces/{first_ws}"),
            DEV_BOB_UPN,
            None,
        )
        .await;
    let view: WorkspaceView = ok(v);
    assert_eq!(view.held_until, Some(held_until));
    assert_eq!(view.app_id.as_deref(), Some(app.app.id.as_str()));

    // A held disk never blocks opening: a fresh workspace with the same name.
    let reopened = lab.open_ok("keeper", json!({})).await;
    assert!(reopened.workspace_created);
    assert_ne!(reopened.workspace.id, first_ws);
    assert_eq!(reopened.workspace.name, "keeper");

    // A helper stop reporting the draft's digest makes the disk clean; then delete deletes.
    let token = lab.pod_token(&reopened.workspace.id).await;
    let digest = lab.snapshot(&token).await.tree_digest;
    let (st, v) = lab
        .pod(
            "POST",
            "/api/v1/pod/stop",
            &token,
            Some(json!({ "tree_digest": digest })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        lab.status("keeper").await.disk_state,
        Some(DiskState::Clean)
    );
    let (st, v) = lab
        .user("DELETE", "/api/v1/workspaces/keeper", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(ok::<WorkspaceDeleteResponse>(v).deleted);
    assert_eq!(
        lab.parts
            .runtime
            .get_state(&reopened.workspace.id)
            .await
            .unwrap()
            .delete_calls,
        1
    );

    // The held disk is outside the quota: five more workspaces fit beside it.
    for (n, name) in ["q-1", "q-2", "q-3", "q-4", "q-5"].iter().enumerate() {
        let (st, v) = lab
            .user(
                "POST",
                "/api/v1/workspaces",
                DEV_BOB_UPN,
                Some(json!({ "env_id": ENV, "name": name })),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "workspace {n}: {v}");
        let up: WorkspaceUpResponse = ok(v);
        let (st, _) = lab
            .user(
                "POST",
                &format!("/api/v1/workspaces/{}/stop", up.workspace.id),
                DEV_BOB_UPN,
                None,
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    let quota = lab
        .parts
        .store
        .quota_for_owner(DEV_BOB_PRINCIPAL_ID, 2, 5)
        .await
        .unwrap();
    assert_eq!(quota.total_workspaces, 5);
    let (st, _) = lab
        .user(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": ENV, "name": "q-6" })),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);

    // Before expiry nothing is disposed of; after it the reconciler deletes the disk.
    let report = reconcile_once(&lab.state, Utc::now() + chrono::Duration::days(13)).await;
    assert_eq!(report.held_disposed, 0);
    let report = reconcile_once(&lab.state, held_until + chrono::Duration::minutes(1)).await;
    assert_eq!(report.held_disposed, 1);
    assert_eq!(
        lab.parts
            .runtime
            .get_state(&first_ws)
            .await
            .unwrap()
            .delete_calls,
        1
    );
    assert!(lab
        .parts
        .store
        .get_workspace_by_id(&first_ws)
        .await
        .unwrap()
        .is_none());
    assert!(lab.status("keeper").await.held.is_empty());
    assert!(lab
        .parts
        .store
        .list_audit_events(200)
        .await
        .unwrap()
        .iter()
        .any(|e| e.action == "ws.held_expired"
            && e.workspace_id.as_deref() == Some(first_ws.as_str())));
}

#[tokio::test]
async fn revocation_holds_an_unsaved_app_disk_and_leaves_the_app_alone() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Revoked").await;
    let open = lab.open_ok("revoked", json!({})).await;
    let before = lab.parts.apps.get_app(&app.app.id).await.unwrap().unwrap();

    lab.parts
        .dev_dir
        .remove_group(DEV_BOB_PRINCIPAL_ID, DEV_GROUP_FI_ID)
        .await;
    let report = revocation_sweep_once(&lab.state).await;
    assert_eq!(report.revoked, 1);

    let ws = lab
        .parts
        .store
        .get_workspace_by_id(&open.workspace.id)
        .await
        .unwrap()
        .unwrap();
    assert!(ws.is_held());
    assert_eq!(ws.held_reason.as_deref(), Some("access revoked"));
    assert_eq!(ws.disk_state, Some(DiskState::Unknown));
    assert_eq!(
        lab.parts
            .runtime
            .get_state(&ws.id)
            .await
            .unwrap()
            .delete_calls,
        0
    );
    let after = lab.parts.apps.get_app(&app.app.id).await.unwrap().unwrap();
    assert_eq!(after, before, "the app record is untouched");

    // Administrators see and act on held disks; nobody else does.
    let (st, _) = lab
        .user("GET", "/api/v1/admin/held", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = lab
        .user("GET", "/api/v1/admin/held", DEV_DANA_UPN, None)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let list: HeldListResponse = ok(v);
    assert_eq!(list.held.len(), 1);
    assert_eq!(list.held[0].app_id, app.app.id);
    let release = |body: Value| {
        let lab = &lab;
        let id = ws.id.clone();
        async move {
            lab.user(
                "POST",
                &format!("/api/v1/admin/held/{id}/release"),
                DEV_DANA_UPN,
                Some(body),
            )
            .await
        }
    };
    let (st, v) =
        release(json!({ "action": "extend", "days": 7, "reason": "owner on leave" })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let extended: WorkspaceView = ok(v);
    assert!(extended.held_until.unwrap() > ws.held_until.unwrap());
    let (st, v) = release(json!({ "action": "return", "reason": "owner asked" })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let returned: WorkspaceView = ok(v);
    assert!(returned.held_until.is_none());
    assert_eq!(returned.name, "revoked");
    let (st, _) = release(json!({ "action": "discard", "reason": "again" })).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "no longer held");
}

#[tokio::test]
async fn pod_app_routes_refuse_standalone_workspaces() {
    let lab = Lab::new().await;
    let (_, v) = lab
        .user(
            "POST",
            "/api/v1/workspaces",
            DEV_BOB_UPN,
            Some(json!({ "env_id": ENV, "name": "plain" })),
        )
        .await;
    let up: WorkspaceUpResponse = ok(v);
    assert!(up.workspace.app_id.is_none());
    let token = lab.pod_token(&up.workspace.id).await;
    for (method, uri) in [
        ("GET", "/api/v1/pod/app"),
        ("GET", "/api/v1/pod/app/source"),
    ] {
        let (st, v) = lab.pod(method, uri, &token, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{uri}: {v}");
    }
    // A standalone workspace needs no writer session and deletes as before.
    let (st, _) = lab
        .user(
            "POST",
            "/api/v1/workspaces/plain/tunnel-ticket",
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // A delete the runtime refuses leaves the workspace present and stopped, not deleted.
    lab.parts.runtime.set_failing(&[RuntimeCall::Delete]);
    let (st, v) = lab
        .user("DELETE", "/api/v1/workspaces/plain", DEV_BOB_UPN, None)
        .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    assert_eq!(v["error"]["code"], "runtime_error");
    let kept = lab
        .parts
        .store
        .get_workspace_by_id(&up.workspace.id)
        .await
        .unwrap()
        .expect("still present");
    assert_eq!(
        kept.desired_state,
        agent_devbox_protocol::WorkspaceDesiredState::Stopped
    );
    lab.parts.runtime.set_failing(&[]);
    let (_, v) = lab
        .user("DELETE", "/api/v1/workspaces/plain", DEV_BOB_UPN, None)
        .await;
    assert!(ok::<WorkspaceDeleteResponse>(v).deleted);
}

#[tokio::test]
async fn a_replaced_chat_cannot_stop_the_app() {
    let lab = Lab::new().await;
    lab.create("c", "Shared").await;
    let first = lab.open_ok("shared", json!({})).await;
    let second = lab.open_ok("shared", json!({ "take_over": true })).await;
    let stop = |session: Option<String>| {
        let lab = &lab;
        async move {
            let mut headers = vec![("x-dev-user", DEV_BOB_UPN)];
            if let Some(session) = &session {
                headers.push((EDITOR_SESSION_HEADER, session));
            }
            let (st, v) = lab
                .send(
                    "POST",
                    "/api/v1/apps/shared/stop",
                    &headers,
                    Some(json!({})),
                )
                .await;
            (st, v["error"]["details"]["reason"].clone())
        }
    };
    let ws = second.workspace.id.clone();
    let running = || async {
        let state = lab.parts.runtime.get_state(&ws).await.unwrap();
        state.status == agent_devbox_protocol::WorkspaceRuntimeStatus::Running
    };
    assert_eq!(
        stop(Some(first.editor_session.id)).await,
        (
            StatusCode::CONFLICT,
            json!(reasons::WRITER_SESSION_REPLACED)
        )
    );
    assert!(running().await);
    assert_eq!(stop(Some(second.editor_session.id)).await.0, StatusCode::OK);
    assert!(!running().await);
    // The owner's own stop names no session.
    lab.open_ok("shared", json!({})).await;
    assert_eq!(stop(None).await.0, StatusCode::OK);
    assert!(!running().await);
}

#[tokio::test]
async fn a_restored_database_deletes_no_held_disk() {
    let lab = Lab::new().await;
    lab.create("c", "Held").await;
    let open = lab.open_ok("held", json!({})).await;
    let (st, v) = lab
        .user(
            "DELETE",
            &format!("/api/v1/workspaces/{}", open.workspace.id),
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let flag = agent_devbox_server::apps::release_store::RESTORE_PENDING;
    let expired = Utc::now() + chrono::Duration::days(60);
    lab.parts
        .apps
        .set_control_flag(flag, Utc::now())
        .await
        .unwrap();
    // Its owner may have got the disk back after the backup was taken.
    assert_eq!(reconcile_once(&lab.state, expired).await.held_disposed, 0);
    lab.parts.apps.clear_control_flag(flag).await.unwrap();
    assert_eq!(reconcile_once(&lab.state, expired).await.held_disposed, 1);
}
