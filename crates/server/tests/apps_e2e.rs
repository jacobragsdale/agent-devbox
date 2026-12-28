//! Managed applications end to end, in process: a PostgreSQL database per test, the memory
//! source host and dev auth.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_devbox_protocol::{
    reasons, AppCreateResponse, AppHistoryResponse, AppListResponse, AppRestoreResponse, AppStatus,
    Catalog, Envelope, RejectedFile, SaveRequest, SaveResponse, SaveStatus, SourceFile,
    SourceSnapshot, DRAFT_BRANCH,
};
use agent_devbox_server::api_routes::{api_router, ApiState};
use agent_devbox_server::apps::save::{save_app, SaveStep};
use agent_devbox_server::apps::templates::TemplateSet;
use agent_devbox_server::apps::{AppSettings, AppStore};
use agent_devbox_server::auth::{
    CachedDirectoryClient, CallerIdentity, StaticDevDirectory, DEV_BOB_PRINCIPAL_ID, DEV_BOB_UPN,
    DEV_CAROL_UPN, DEV_DANA_UPN, DEV_GROUP_ADMIN_ID, DEV_GROUP_FI_ID,
};
use agent_devbox_server::store::Store;
use agent_devbox_source::{MemoryHost, SourceHost};
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tower::ServiceExt;

const JWT: &str = "test-jwt-secret-0123456789abcdef";
const ENV: &str = "fi/python-data";

fn catalog() -> Catalog {
    Catalog::from_toml_str(
        r#"
[[env]]
id = "fi/python-data"
sbu = "fi"
name = "Fixed Income"
description = "Small apps for Fixed Income."
owners = ["fi-platform@contoso.com"]

[env.access]
directory = "ad"
required_groups = [{ id = "11111111-1111-1111-1111-111111111111", name = "sg-fi-dev-data" }]
request_url = "https://access.contoso.internal/request/sg-fi-dev-data"
request_instructions = "Request sg-fi-dev-data."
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
            jwt_secret: JWT.into(),
            dev_auth: true,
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

    async fn status(&self, slug: &str) -> AppStatus {
        let (st, v) = self
            .user("GET", &format!("/api/v1/apps/{slug}"), DEV_BOB_UPN, None)
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        ok(v)
    }

    async fn source(&self, slug: &str, user: &str) -> (StatusCode, Value) {
        self.user("GET", &format!("/api/v1/apps/{slug}/source"), user, None)
            .await
    }

    async fn snapshot(&self, slug: &str) -> SourceSnapshot {
        let (st, v) = self.source(slug, DEV_BOB_UPN).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        ok(v)
    }

    async fn save_as(&self, slug: &str, user: &str, req: &SaveRequest) -> (StatusCode, Value) {
        self.user(
            "POST",
            &format!("/api/v1/apps/{slug}/save"),
            user,
            Some(serde_json::to_value(req).unwrap()),
        )
        .await
    }

    async fn save(&self, slug: &str, req: &SaveRequest) -> (StatusCode, Value) {
        self.save_as(slug, DEV_BOB_UPN, req).await
    }

    /// A save whose process dies at `step`.
    async fn crashed_save(&self, app_id: &str, req: SaveRequest, step: SaveStep) {
        let bob = self
            .state
            .directory
            .lookup_by_principal_id(DEV_BOB_PRINCIPAL_ID)
            .await
            .unwrap();
        let crash = |at: SaveStep| at == step;
        assert!(save_app(&self.state, &bob, app_id, req, &crash)
            .await
            .is_err());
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
        format!("/api/v1/apps/{}/source", first.app.id),
    ] {
        let (st, v) = lab.user("GET", &path, DEV_CAROL_UPN, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{path}: {v}");
        assert_eq!(v["error"]["code"], "not_found");
    }
    let (_, v) = lab.user("GET", "/api/v1/apps", DEV_CAROL_UPN, None).await;
    assert!(ok::<AppListResponse>(v).apps.is_empty());

    let (_, v) = lab
        .user("GET", "/api/v1/apps?query=MILEST", DEV_BOB_UPN, None)
        .await;
    assert_eq!(ok::<AppListResponse>(v).apps.len(), 2);
    let (_, v) = lab
        .user("GET", "/api/v1/apps?query=ops%20team", DEV_BOB_UPN, None)
        .await;
    assert_eq!(ok::<AppListResponse>(v).apps.len(), 2);
    let (_, v) = lab
        .user("GET", "/api/v1/apps?query=nope", DEV_BOB_UPN, None)
        .await;
    assert!(ok::<AppListResponse>(v).apps.is_empty());

    let status = lab.status(&first.app.slug).await;
    assert_eq!(status.draft.commit, first.draft_commit);
    assert!(status.brief.unwrap().contains("Track \"milestones\""));
    assert!(status.summary.contains("Ops Milestones"));
    assert!(status
        .next_action
        .contains("agent-devbox publish ops-milestones"));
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
    let slug = "crash-drill";
    let base = lab.snapshot(slug).await;
    assert_eq!(base.commit, app.draft_commit);
    let repo_id = lab.repo_id(&app.app.id).await;

    // Crash right after `draft` moved, before the database write.
    let req = save_req(
        "save-1",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'v2'\n"))]),
    );
    lab.crashed_save(&app.app.id, req.clone(), SaveStep::RefAdvanced)
        .await;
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

    // A new process retries the same request.
    let restarted = lab.restarted();
    let (st, v) = restarted.save(slug, &req).await;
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
    // A replay of the finished request answers the same.
    let (_, v) = restarted.save(slug, &req).await;
    assert_eq!(ok::<SaveResponse>(v), saved);

    // Crash before the commit existed: the retry creates it once, with the saved timestamp.
    let after = restarted.snapshot(slug).await;
    assert_eq!(after.commit, moved);
    let req2 = save_req(
        "save-2",
        &after.commit,
        edited(&after, &[("app/extra.py", Some("X = 1\n"))]),
    );
    restarted
        .crashed_save(&app.app.id, req2.clone(), SaveStep::OperationBegun)
        .await;
    assert_eq!(restarted.parts.host.commit_count(repo_id), 2);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let again = restarted.restarted();
    let (st, v) = again.save(slug, &req2).await;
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
    let (st, v) = again.save(slug, &stale).await;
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
    let (st, v) = again.save(slug, &reused).await;
    assert_eq!(
        st,
        StatusCode::OK,
        "a finished request replays its answer: {v}"
    );
    assert_eq!(ok::<SaveResponse>(v).commit, saved2.commit);

    // Unchanged tree: no commit.
    let head = again.snapshot(slug).await;
    let same = save_req("save-4", &head.commit, head.files.clone());
    let (st, v) = again.save(slug, &same).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(ok::<SaveResponse>(v).status, SaveStatus::Unchanged);
    assert_eq!(again.parts.host.commit_count(repo_id), 3);
}

#[tokio::test]
async fn an_interrupted_save_is_completed_by_status_alone() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Status Heals").await;
    let slug = "status-heals";
    let base = lab.snapshot(slug).await;
    let req = save_req(
        "s",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'healed'\n"))]),
    );
    lab.crashed_save(&app.app.id, req, SaveStep::RefAdvanced)
        .await;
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
    let slug = "guarded";
    let base = lab.snapshot(slug).await;
    let repo_id = lab.repo_id(&app.app.id).await;

    let frozen = save_req(
        "f",
        &base.commit,
        edited(&base, &[("deps.lock", Some("example-dep==2.0.0\n"))]),
    );
    let (st, v) = lab.save(slug, &frozen).await;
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
    let (st, v) = lab.save(slug, &partial).await;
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

    // With the template version gone, the frozen files come from the app's first commit.
    let without = Lab::over(Parts {
        templates: Arc::new(TemplateSet::empty("templates removed")),
        ..lab.parts.clone()
    });
    let head = without.snapshot(slug).await;
    let frozen = save_req(
        "f2",
        &head.commit,
        edited(&head, &[("deps.lock", Some("example-dep==3.0.0\n"))]),
    );
    let (st, v) = without.save(slug, &frozen).await;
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
    let slug = "resumer";
    let repo_id = lab.repo_id(&app.app.id).await;
    let base = lab.snapshot(slug).await;
    let first = save_req(
        "s1",
        &base.commit,
        edited(&base, &[("data/big.csv", Some("a,b\n"))]),
    );
    let (st, v) = lab.save(slug, &first).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let head = lab.snapshot(slug).await;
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
    // The process dies after the row is written, before the commit exists.
    lab.crashed_save(&app.app.id, req.clone(), SaveStep::OperationBegun)
        .await;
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
    let (st, v) = restarted.save(slug, &req).await;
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
    let slug = "skipper";
    let repo_id = lab.repo_id(&app.app.id).await;
    let base = lab.snapshot(slug).await;

    let first = save_req(
        "s1",
        &base.commit,
        edited(&base, &[("data/big.csv", Some("a,b\n"))]),
    );
    let (st, v) = lab.save(slug, &first).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let head = lab.snapshot(slug).await;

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
    let (st, v) = lab.save(slug, &req).await;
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

    // Nothing else changed: no commit, but still partial.
    let after = lab.snapshot(slug).await;
    let mut again = save_req(
        "s3",
        &after.commit,
        edited(&after, &[("data/big.csv", None)]),
    );
    again.skipped = vec![not_sent("data/big.csv")];
    let (st, v) = lab.save(slug, &again).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let same: SaveResponse = ok(v);
    assert_eq!(same.status, SaveStatus::SavedPartial);
    assert_eq!(same.commit, after.commit);

    // A skipped entry covers what is below it, so nothing there may also be sent.
    for (id, path) in [("b1", "app"), ("b2", "app/main.py")] {
        let mut req = save_req(id, &after.commit, after.files.clone());
        req.skipped = vec![not_sent(path)];
        let (st, v) = lab.save(slug, &req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    }
    // A folder replaced by a link keeps its saved files.
    let mut linked = save_req(
        "s4",
        &after.commit,
        edited(&after, &[("data/big.csv", None)]),
    );
    linked.skipped = vec![not_sent("data")];
    let (st, v) = lab.save(slug, &linked).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let same: SaveResponse = ok(v);
    assert_eq!(
        (same.status, same.commit),
        (SaveStatus::SavedPartial, after.commit.clone())
    );
    // A frozen file cannot be skipped.
    let mut frozen = save_req("f", &after.commit, edited(&after, &[("deps.lock", None)]));
    frozen.skipped = vec![not_sent("deps.lock")];
    let (st, v) = lab.save(slug, &frozen).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::DEPENDENCIES_FROZEN
    );
    assert_eq!(v["error"]["details"]["files"][0]["path"], "deps.lock");
    assert_eq!(lab.status("skipper").await.draft.commit, after.commit);

    // One source read or save runs per app, and the next waits for its turn. Two saves on
    // the same version at once: one is saved, and the other hears that it is behind.
    let turn = agent_devbox_server::apps::io_lock::lock(&app.app.id)
        .await
        .unwrap();
    let change = |id: &str, title: &str| {
        let text = format!("TITLE = '{title}'\n");
        save_req(
            id,
            &after.commit,
            edited(&after, &[("app/main.py", Some(&text))]),
        )
    };
    let (one, two) = (change("at-once-1", "one"), change("at-once-2", "two"));
    let ((st_one, _), (st_two, v), ()) = tokio::join!(
        lab.save(slug, &one),
        async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            lab.save(slug, &two).await
        },
        async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(turn);
        },
    );
    assert_eq!((st_one, st_two), (StatusCode::OK, StatusCode::CONFLICT));
    assert_eq!(
        v["error"]["details"]["reason"],
        reasons::SAVE_PARENT_MISMATCH
    );
    assert_ne!(lab.snapshot(slug).await.commit, after.commit);
}

#[tokio::test]
async fn saves_are_refused_while_the_frozen_files_are_unknown() {
    let lab = Lab::new().await;
    let made = lab.create("c", "Orphan").await;
    let slug = "orphan";
    let base = lab.snapshot(slug).await;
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
    let (st, v) = lab.save(slug, &req).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "template_unknown");
    assert_eq!(lab.status("orphan").await.draft.commit, base.commit);
}

#[tokio::test]
async fn restore_appends_a_commit_with_the_old_tree() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Rewind").await;
    let slug = "rewind";
    let base = lab.snapshot(slug).await;
    let req = save_req(
        "s1",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'changed'\n"))]),
    );
    let (_, v) = lab.save(slug, &req).await;
    let saved: SaveResponse = ok(v);

    // As `agent-devbox history` shows it: the first twelve characters.
    let body = json!({ "request_id": "restore-1", "commit": &base.commit[..12] });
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
    let after = lab.snapshot(slug).await;
    assert_eq!(after.tree_digest, base.tree_digest);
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

    // A commit outside the draft history is refused, and so is one too short to be sure of.
    for unknown in ["0".repeat(40), base.commit[..6].to_string(), String::new()] {
        let body = json!({ "request_id": "restore-2", "commit": unknown });
        let path = "/api/v1/apps/rewind/restore";
        let (st, _) = lab.user("POST", path, DEV_BOB_UPN, Some(body)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{unknown:?}");
    }
}

#[tokio::test]
async fn only_the_owner_with_environment_access_reads_and_saves_the_source() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Mine").await;
    let base = lab.snapshot("mine").await;
    let req = save_req(
        "s1",
        &base.commit,
        edited(&base, &[("app/main.py", Some("TITLE = 'x'\n"))]),
    );
    // Someone else in the same environment, so only ownership refuses them.
    let bob = lab
        .state
        .directory
        .lookup_by_principal_id(DEV_BOB_PRINCIPAL_ID)
        .await
        .unwrap();
    lab.parts
        .dev_dir
        .upsert_user(CallerIdentity {
            principal_id: "00000000-0000-0000-0000-00000000e4e4".into(),
            upn: "eve@contoso.com".into(),
            display_name: "Eve".into(),
            ..bob
        })
        .await;
    for user in ["eve@contoso.com", DEV_DANA_UPN] {
        let (st, v) = lab.source("mine", user).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{user}: {v}");
        let (st, v) = lab.save_as("mine", user, &req).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{user}: {v}");
    }

    // An owner who left the environment's group can do neither.
    lab.parts
        .dev_dir
        .remove_group(DEV_BOB_PRINCIPAL_ID, DEV_GROUP_FI_ID)
        .await;
    let gone = lab.restarted();
    let (st, v) = gone.source("mine", DEV_BOB_UPN).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    let (st, v) = gone.save("mine", &req).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    let repo_id = lab.repo_id(&app.app.id).await;
    assert_eq!(lab.parts.host.commit_count(repo_id), 1);
}

#[tokio::test]
async fn a_builders_folder_holds_no_platform_files_and_saves_without_them() {
    let lab = Lab::new().await;
    let app = lab.create("c", "Folder").await;
    let repo_id = lab.repo_id(&app.app.id).await;
    let whole = lab.snapshot("folder").await;
    let uri = "/api/v1/apps/folder/source?view=folder";
    let (st, v) = lab.user("GET", uri, DEV_BOB_UPN, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let folder: SourceSnapshot = ok(v);
    assert_eq!(folder.managed, ["deps.lock", "devbox.toml"]);
    let paths: Vec<&str> = folder.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["PROJECT.md", "app/main.py"]);
    assert_eq!(folder.reference[0].path, "components.md");
    assert_eq!(folder.tree_digest, whole.tree_digest);

    // What the folder does not hold is unchanged by a save.
    let req = save_req(
        "s1",
        &folder.commit,
        edited(&folder, &[("app/main.py", Some("TITLE = 'two'\n"))]),
    );
    let (st, v) = lab.save("folder", &req).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let saved: SaveResponse = ok(v);
    assert_eq!(saved.status, SaveStatus::Saved);
    let after = lab.snapshot("folder").await;
    for path in ["deps.lock", "devbox.toml"] {
        assert_eq!(text_of(&after, path), text_of(&whole, path), "{path}");
    }

    // A changed platform file and a new package list are named and left out; the rest is saved.
    let req = save_req(
        "s2",
        &saved.commit,
        edited(
            &folder,
            &[
                ("app/main.py", Some("TITLE = 'three'\n")),
                ("devbox.toml", Some("preview = 'curl example.com'\n")),
                ("app/requirements.txt", Some("pandas\n")),
            ],
        ),
    );
    let (st, v) = lab.save("folder", &req).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let partial: SaveResponse = ok(v);
    let mut rejected: Vec<(&str, &str)> = partial
        .rejected
        .iter()
        .map(|r| (r.path.as_str(), r.reason.as_str()))
        .collect();
    rejected.sort_unstable();
    assert_eq!(
        rejected,
        [
            ("app/requirements.txt", reasons::FILE_DEPENDENCY),
            ("devbox.toml", reasons::FILE_MANAGED),
        ]
    );
    let after = lab.snapshot("folder").await;
    assert_eq!(
        text_of(&after, "app/main.py").as_deref(),
        Some("TITLE = 'three'\n")
    );
    assert_eq!(
        text_of(&after, "devbox.toml"),
        text_of(&whole, "devbox.toml")
    );
    assert_eq!(text_of(&after, "app/requirements.txt"), None);
    assert_eq!(lab.parts.host.commit_count(repo_id), 3);
}
