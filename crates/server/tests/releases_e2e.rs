//! Releases, access, confirmations, the deployer API, the gateway, the portal, pause and
//! reconcile, end to end in process: a PostgreSQL database per test, the memory source host, the dev directory, and a fake deployer that keeps its own stamped
//! revisions.

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent_devbox_protocol::{
    reasons, AccessChangeResponse, AccessCheckResponse, AdminAppRow, AppCreateResponse,
    AppHistoryResponse, AppStatus, BuildStatus, Catalog, ConfirmationRequired, ConfirmationState,
    ConfirmationView, DesiredPreviews, DesiredResponse, DesiredState, DirectoryKind, Envelope,
    ObservedAck, ObservedDeployment, ObservedState, PreviewState, PreviewView, ReconcileReport,
    ReleaseListResponse, ReleaseView, RequestedState, SaveRequest, SaveResponse, SourceFile,
    SourceSnapshot, Target, DRAFT_BRANCH, RELEASED_BRANCH,
};
use agent_devbox_server::api_routes::{api_router, ApiState};
use agent_devbox_server::apps::maintenance::apps_tick;
use agent_devbox_server::apps::release_store::{ObservedOutcome, ObservedUpdate, RESTORE_PENDING};
use agent_devbox_server::apps::secrets::SecretSource;
use agent_devbox_server::apps::templates::TemplateSet;
use agent_devbox_server::apps::{AppSettings, AppStore};
use agent_devbox_server::auth::{
    CachedDirectoryClient, CallerIdentity, StaticDevDirectory, DEV_BOB_PRINCIPAL_ID, DEV_BOB_UPN,
    DEV_CAROL_PRINCIPAL_ID, DEV_CAROL_UPN, DEV_DANA_UPN, DEV_GROUP_ADMIN_ID, DEV_GROUP_FI_ID,
};
use agent_devbox_server::store::Store;
use agent_devbox_source::{BuildRunState, MemoryHost, SourceHost};
use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use chrono::Utc;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tower::ServiceExt;

const JWT: &str = "test-jwt-secret-0123456789abcdef";
const ENV: &str = "fi/python-data";
const PORTAL: &str = "https://devbox.example.com";
const PROD_DOMAIN: &str = "apps.example.net";
const DEV_DOMAIN: &str = "review.example.org";
const DEV_DEPLOYER: &str = "fixture-dev-deployer-credential";
const PROD_DEPLOYER: &str = "fixture-prod-deployer-credential";
const GATEWAY: &str = "fixture-gateway-shared-value";
const PRELOGIN: &str = "__Host-adb-prelogin";
/// The platform commit `MemoryHost` reports for every build run.
const PIPELINE_COMMIT: &str = "0000000000000000000000000000000000000000";

const APPROVER_GROUP: &str = "44444444-4444-4444-4444-444444444444";
const ERIN_ID: &str = "00000000-0000-0000-0000-00000000e1e1";
const ERIN_UPN: &str = "erin@contoso.com";
const FRANK_ID: &str = "00000000-0000-0000-0000-00000000f1f1";
const FRANK_UPN: &str = "frank@contoso.com";
const GUS_ID: &str = "00000000-0000-0000-0000-000000006051";
const GUS_UPN: &str = "gus@contoso.com";
const VIEWERS_GROUP: &str = "55555555-5555-5555-5555-555555555555";
const VIEWERS_NAME: &str = "sg-ops-viewers";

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

fn person(id: &str, upn: &str, name: &str, groups: &[(&str, &str)]) -> CallerIdentity {
    CallerIdentity {
        principal_id: id.into(),
        upn: upn.into(),
        display_name: name.into(),
        directory: DirectoryKind::Ad,
        enabled: true,
        groups: groups
            .iter()
            .map(|(id, name)| agent_devbox_protocol::GroupRef {
                id: (*id).into(),
                name: (*name).into(),
            })
            .collect(),
    }
}

async fn directory() -> Arc<StaticDevDirectory> {
    let dir = StaticDevDirectory::seeded();
    dir.upsert_user(person(
        ERIN_ID,
        ERIN_UPN,
        "Erin Approver",
        &[(APPROVER_GROUP, "sg-adb-app-approvers")],
    ))
    .await;
    dir.upsert_user(person(
        FRANK_ID,
        FRANK_UPN,
        "Frank Viewer",
        &[(VIEWERS_GROUP, VIEWERS_NAME)],
    ))
    .await;
    dir.upsert_user(person(GUS_ID, GUS_UPN, "Gus Viewer", &[]))
        .await;
    Arc::new(dir)
}

#[derive(Clone)]
struct Parts {
    db: common::Db,
    store: Store,
    apps: AppStore,
    host: MemoryHost,
    dev_dir: Arc<StaticDevDirectory>,
    templates: Arc<TemplateSet>,
}

struct Lab {
    parts: Parts,
    state: ApiState,
    cache: Arc<CachedDirectoryClient<StaticDevDirectory>>,
    router: Router,
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| json!({ "raw": self.text }))
    }

    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }

    /// The value of the `Set-Cookie` that sets `name`, if any.
    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|c| c.strip_prefix(&format!("{name}=")))
            .map(|rest| rest.split(';').next().unwrap_or("").to_string())
    }

    fn reason(&self) -> Option<String> {
        self.json()["error"]["details"]["reason"]
            .as_str()
            .map(str::to_string)
    }
}

impl Lab {
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn with(adjust: impl FnOnce(&mut AppSettings)) -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/templates");
        let db = common::db().await;
        let parts = Parts {
            store: db.store.clone(),
            apps: db.apps.clone(),
            db,
            host: MemoryHost::new(),
            dev_dir: directory().await,
            templates: Arc::new(TemplateSet::load(&dir).expect("fixture templates")),
        };
        let mut settings = AppSettings {
            portal_url: PORTAL.into(),
            admin_group: Some(DEV_GROUP_ADMIN_ID.into()),
            approver_group: Some(APPROVER_GROUP.into()),
            apps_prod_domain: Some(PROD_DOMAIN.into()),
            apps_dev_domain: Some(DEV_DOMAIN.into()),
            deployer_token_dev: Some(SecretSource::value(DEV_DEPLOYER)),
            deployer_token_prod: Some(SecretSource::value(PROD_DEPLOYER)),
            gateway_secret: Some(SecretSource::value(GATEWAY)),
            ..AppSettings::default()
        };
        adjust(&mut settings);
        Self::over(parts, settings)
    }

    fn over(parts: Parts, settings: AppSettings) -> Self {
        let cache = Arc::new(CachedDirectoryClient::with_default_ttl(
            parts.dev_dir.clone(),
        ));
        let state = ApiState {
            catalog: Arc::new(catalog()),
            store: parts.store.clone(),
            directory: cache.clone(),
            jwt_secret: JWT.into(),
            dev_auth: true,
            apps: parts.apps.clone(),
            source: Arc::new(parts.host.clone()),
            templates: parts.templates.clone(),
            app_settings: settings,
        };
        let router = api_router(state.clone());
        Self {
            parts,
            state,
            cache,
            router,
        }
    }

    async fn raw(&self, method: &str, uri: &str, headers: &[(&str, &str)], body: Body) -> Reply {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let resp = self
            .router
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 64 * 1024 * 1024).await.unwrap();
        Reply {
            status,
            headers,
            text: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn json(&self, method: &str, uri: &str, user: &str, body: Option<Value>) -> Reply {
        match body {
            Some(v) => {
                self.raw(
                    method,
                    uri,
                    &[("x-dev-user", user), ("content-type", "application/json")],
                    Body::from(serde_json::to_vec(&v).unwrap()),
                )
                .await
            }
            None => {
                self.raw(method, uri, &[("x-dev-user", user)], Body::empty())
                    .await
            }
        }
    }

    async fn ok<T: DeserializeOwned>(
        &self,
        method: &str,
        uri: &str,
        user: &str,
        body: Option<Value>,
    ) -> T {
        let reply = self.json(method, uri, user, body).await;
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{method} {uri}: {}",
            reply.text
        );
        data(reply.json())
    }

    async fn create(&self, name: &str) -> AppCreateResponse {
        self.ok(
            "POST",
            "/api/v1/apps",
            DEV_BOB_UPN,
            Some(json!({
                "request_id": format!("create-{}", name.len() * 31 + name.bytes().map(usize::from).sum::<usize>()),
                "name": name,
                "purpose": "Track milestones",
                "env_id": ENV,
                "template": "mini",
            })),
        )
        .await
    }

    async fn snapshot(&self, slug: &str) -> SourceSnapshot {
        let uri = format!("/api/v1/apps/{slug}/source");
        self.ok("GET", &uri, DEV_BOB_UPN, None).await
    }

    /// Saves `app/main.py` with `text` and returns the new commit.
    async fn save(&self, slug: &str, request_id: &str, text: &str) -> String {
        let base = self.snapshot(slug).await;
        let mut files: Vec<SourceFile> = base
            .files
            .iter()
            .filter(|f| f.path != "app/main.py")
            .cloned()
            .collect();
        files.push(SourceFile {
            path: "app/main.py".into(),
            executable: false,
            content_b64: base64::engine::general_purpose::STANDARD.encode(text.as_bytes()),
        });
        let req = SaveRequest {
            request_id: request_id.into(),
            message: Some(format!("save {request_id}")),
            expected_parent: base.commit.clone(),
            files,
            skipped: Vec::new(),
        };
        let saved: SaveResponse = self
            .ok(
                "POST",
                &format!("/api/v1/apps/{slug}/save"),
                DEV_BOB_UPN,
                Some(serde_json::to_value(&req).unwrap()),
            )
            .await;
        saved.commit
    }

    async fn deploy(&self, slug: &str, request_id: &str, commit: Option<&str>) -> Reply {
        self.json(
            "POST",
            &format!("/api/v1/apps/{slug}/releases"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": request_id, "commit": commit })),
        )
        .await
    }

    async fn deploy_ok(&self, slug: &str, request_id: &str) -> ReleaseView {
        let reply = self.deploy(slug, request_id, None).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
        data(reply.json())
    }

    async fn release(&self, slug: &str, number: u32) -> ReleaseView {
        self.ok(
            "GET",
            &format!("/api/v1/apps/{slug}/releases/{number}"),
            DEV_BOB_UPN,
            None,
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

    async fn status(&self, slug: &str) -> AppStatus {
        self.ok("GET", &format!("/api/v1/apps/{slug}"), DEV_BOB_UPN, None)
            .await
    }

    async fn deployer(&self, method: &str, uri: &str, token: &str, body: Option<Value>) -> Reply {
        let auth = format!("Bearer {token}");
        match body {
            Some(v) => {
                self.raw(
                    method,
                    uri,
                    &[
                        ("authorization", &auth),
                        ("content-type", "application/json"),
                    ],
                    Body::from(serde_json::to_vec(&v).unwrap()),
                )
                .await
            }
            None => {
                self.raw(method, uri, &[("authorization", &auth)], Body::empty())
                    .await
            }
        }
    }

    async fn desired(&self, target: Target) -> DesiredResponse {
        let reply = self
            .deployer(
                "GET",
                &format!("/deployer/v1/{}/desired", target.as_str()),
                token_for(target),
                None,
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
        data(reply.json())
    }

    /// The fake dev deployer imports the build named in `desired`.
    async fn built(&self, release: &ReleaseView, digest: &str) -> Reply {
        let desired = self.desired(Target::Dev).await;
        let entry = desired
            .deployments
            .iter()
            .find(|d| d.release_id == release.release_id)
            .expect("release in desired dev");
        let build = entry.build.clone().expect("build reference");
        self.deployer(
            "POST",
            "/deployer/v1/dev/built",
            DEV_DEPLOYER,
            Some(json!({
                "outcome": "imported",
                "app_id": release.app_id,
                "release_id": release.release_id,
                "image_digest": digest,
                "evidence": {
                    "app_id": release.app_id,
                    "release_id": release.release_id,
                    "repo_id": entry.repo_id,
                    "source_commit": release.source_commit,
                    "recipe_version": "1",
                    "pipeline_commit": PIPELINE_COMMIT,
                    "run_id": build.run_id,
                    "run_attempt": build.run_attempt,
                    "image_tar_sha256": "e".repeat(64),
                    "checks": [{ "name": "tests", "passed": true }],
                },
            })),
        )
        .await
    }

    /// Build succeeds, the dev deployer imports it, and the fake cluster serves it.
    async fn build_and_serve(&self, cluster: &mut Cluster, slug: &str, number: u32) -> ReleaseView {
        let release = self.release(slug, number).await;
        if release.build != BuildStatus::Built {
            self.parts
                .host
                .set_build_state(&release.release_id, BuildRunState::Succeeded);
            let tracked = self.release(slug, number).await;
            assert!(tracked.build_run_id.is_some(), "{tracked:?}");
            let reply = self.built(&tracked, &digest(number)).await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
        }
        cluster.converge(self, Target::Dev).await;
        let release = self.release(slug, number).await;
        assert_eq!(release.dev.observed, ObservedState::Serving, "{release:?}");
        release
    }

    async fn promote(&self, slug: &str, number: u32, request_id: &str) -> Reply {
        self.json(
            "POST",
            &format!("/api/v1/apps/{slug}/releases/{number}/promote"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": request_id })),
        )
        .await
    }

    async fn access(&self, slug: &str, body: Value) -> Reply {
        self.json(
            "POST",
            &format!("/api/v1/apps/{slug}/access"),
            DEV_BOB_UPN,
            Some(body),
        )
        .await
    }

    async fn access_ok(&self, slug: &str, body: Value) -> AccessChangeResponse {
        let reply = self.access(slug, body).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
        data(reply.json())
    }

    /// Opens the confirmation page as `user`; returns the page and the CSRF token.
    async fn confirm_page(&self, user: &str, id: &str) -> (Reply, Option<String>) {
        let page = self
            .raw(
                "GET",
                &format!("/portal/confirm/{id}"),
                &[("x-dev-user", user)],
                Body::empty(),
            )
            .await;
        let token = page
            .header("set-cookie")
            .and_then(|c| csrf_from(&c, &csrf_name(id)));
        (page, token)
    }

    #[allow(clippy::too_many_arguments)]
    async fn post_decision(
        &self,
        user: &str,
        id: &str,
        decision: &str,
        cookie_token: Option<&str>,
        field_token: Option<&str>,
        origin: Option<&str>,
        fetch_site: Option<&str>,
    ) -> Reply {
        let cookie = cookie_token.map(|t| format!("{}={t}", csrf_name(id)));
        let mut headers = vec![
            ("x-dev-user", user),
            ("content-type", "application/x-www-form-urlencoded"),
        ];
        if let Some(c) = cookie.as_deref() {
            headers.push(("cookie", c));
        }
        if let Some(o) = origin {
            headers.push(("origin", o));
        }
        // What a browser sends for a form a person submitted on this site.
        if let Some(s) = fetch_site {
            headers.push(("sec-fetch-site", s));
            headers.push(("sec-fetch-mode", "navigate"));
            headers.push(("sec-fetch-user", "?1"));
            headers.push(("sec-fetch-dest", "document"));
        }
        let mut form = format!("decision={decision}");
        if let Some(t) = field_token {
            form.push_str(&format!("&csrf={t}"));
        }
        self.raw(
            "POST",
            &format!("/portal/confirm/{id}"),
            &headers,
            Body::from(form),
        )
        .await
    }

    /// The legitimate way: open the page, then submit its form.
    async fn decide(&self, user: &str, id: &str, decision: &str) -> Reply {
        let (page, token) = self.confirm_page(user, id).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.text);
        let token = token.unwrap_or_default();
        self.post_decision(
            user,
            id,
            decision,
            Some(&token),
            Some(&token),
            Some(PORTAL),
            Some("same-origin"),
        )
        .await
    }

    async fn confirm(&self, user: &str, id: &str) {
        let reply = self.decide(user, id, "confirm").await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    }

    async fn confirmation(&self, user: &str, id: &str) -> ConfirmationView {
        self.ok("GET", &format!("/api/v1/confirmations/{id}"), user, None)
            .await
    }

    /// `/_adb/login` on `host`: the pre-login cookie and the management sign-in URL.
    async fn app_login(&self, host: &str, rd: &str) -> (String, String) {
        let start = self
            .raw(
                "GET",
                &format!("/_adb/login?rd={}", enc(rd)),
                &[("x-forwarded-host", host)],
                Body::empty(),
            )
            .await;
        assert_eq!(start.status, StatusCode::FOUND, "{}", start.text);
        let nonce = start.cookie(PRELOGIN).expect("pre-login cookie");
        let set = start.header("set-cookie").unwrap();
        for attr in [
            "Secure",
            "HttpOnly",
            "SameSite=Lax",
            "Path=/",
            "Max-Age=600",
        ] {
            assert!(set.contains(attr), "{set}");
        }
        let location = start.header("location").unwrap();
        assert!(
            location.starts_with(&format!("{PORTAL}/gateway/v1/login?")),
            "{location}"
        );
        (nonce, location[PORTAL.len()..].to_string())
    }

    /// The management hop as `user`: the callback path on the app origin.
    async fn portal_login(&self, user: &str, path: &str) -> Reply {
        self.raw("GET", path, &[("x-dev-user", user)], Body::empty())
            .await
    }

    async fn callback(&self, host: &str, path: &str, nonce: Option<&str>) -> Reply {
        let cookie = nonce.map(|n| format!("{PRELOGIN}={n}"));
        let mut headers = vec![("x-forwarded-host", host)];
        if let Some(c) = cookie.as_deref() {
            headers.push(("cookie", c));
        }
        self.raw("GET", path, &headers, Body::empty()).await
    }

    /// Signs `user` in to `host` the way a browser does and returns the session cookie.
    async fn gateway_session(&self, user: &str, host: &str) -> String {
        let (nonce, login_path) = self.app_login(host, "/dashboard?tab=1").await;
        let login = self.portal_login(user, &login_path).await;
        assert_eq!(login.status, StatusCode::FOUND, "{}", login.text);
        let location = url::Url::parse(&login.header("location").unwrap()).unwrap();
        assert_eq!(location.host_str(), Some(host));
        assert_eq!(location.path(), "/_adb/callback");
        let path_and_query = format!("{}?{}", location.path(), location.query().unwrap());
        let callback = self.callback(host, &path_and_query, Some(&nonce)).await;
        assert_eq!(callback.status, StatusCode::FOUND, "{}", callback.text);
        assert_eq!(
            callback.header("location").as_deref(),
            Some("/dashboard?tab=1")
        );
        assert_eq!(
            callback.cookie(PRELOGIN).as_deref(),
            Some(""),
            "the pre-login cookie is cleared"
        );
        session_from(&callback).expect("session cookie")
    }

    async fn authz(&self, host: &str, session: Option<&str>, method: &str) -> Reply {
        let cookie = session.map(|s| format!("theme=dark; __Host-adb-session={s}; lang=en"));
        let mut headers = vec![
            ("x-adb-gateway-secret", GATEWAY),
            ("x-forwarded-host", host),
            ("x-forwarded-uri", "/dashboard"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-method", method),
        ];
        if let Some(c) = cookie.as_deref() {
            headers.push(("cookie", c));
        }
        self.raw("GET", "/gateway/v1/authz", &headers, Body::empty())
            .await
    }

    /// `user` signs in to `host` and asks to view it.
    async fn view(&self, user: &str, host: &str) -> StatusCode {
        let session = self.gateway_session(user, host).await;
        self.authz(host, Some(&session), "GET").await.status
    }
}

fn csrf_name(subject: &str) -> String {
    let clean: String = subject
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    format!("__Host-adb-csrf-{clean}")
}

fn csrf_from(set_cookie: &str, name: &str) -> Option<String> {
    set_cookie
        .strip_prefix(&format!("{name}="))
        .map(|rest| rest.split(';').next().unwrap_or("").to_string())
}

fn session_from(reply: &Reply) -> Option<String> {
    reply.cookie("__Host-adb-session")
}

fn token_for(target: Target) -> &'static str {
    match target {
        Target::Dev => DEV_DEPLOYER,
        Target::Prod => PROD_DEPLOYER,
    }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn digest(n: u32) -> String {
    format!("sha256:{:064x}", u64::from(n) * 7919 + 17)
}

fn data<T: DeserializeOwned>(v: Value) -> T {
    match serde_json::from_value::<Envelope<T>>(v.clone()).expect("envelope") {
        Envelope::Ok { data, .. } => data,
        Envelope::Err { error, .. } => panic!("unexpected error {error:?} in {v}"),
    }
}

fn host_of(url: &Option<String>) -> String {
    url.as_deref()
        .and_then(|u| u.strip_prefix("https://"))
        .expect("https URL")
        .trim_end_matches('/')
        .to_string()
}

fn prod_host(slug: &str) -> String {
    format!("{slug}.{PROD_DOMAIN}")
}

fn conf_id(c: &ConfirmationView) -> String {
    c.url.rsplit('/').next().unwrap().to_string()
}

/// A fake deployer per target. Like the real one, it refuses a whole app whose newest
/// desired revision is below what it has stamped, and keeps what it has.
#[derive(Default, Clone)]
struct Cluster {
    running: BTreeMap<&'static str, BTreeMap<(String, u32), ObservedDeployment>>,
}

impl Cluster {
    fn deployments(&self, target: Target) -> Vec<ObservedDeployment> {
        self.running
            .get(target.as_str())
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    fn stamped(&self, target: Target, app_id: &str) -> u64 {
        self.deployments(target)
            .iter()
            .filter(|d| d.app_id == app_id)
            .map(|d| d.revision)
            .max()
            .unwrap_or(0)
    }

    /// Applies `desired`, then reports.
    async fn converge(&mut self, lab: &Lab, target: Target) -> ObservedAck {
        let desired = lab.desired(target).await;
        let mut by_app: BTreeMap<String, Vec<_>> = BTreeMap::new();
        for d in desired.deployments {
            by_app.entry(d.app_id.clone()).or_default().push(d);
        }
        let running = self.running.entry(target.as_str()).or_default();
        for (app_id, entries) in by_app {
            let stamped = running
                .values()
                .filter(|d| d.app_id == app_id)
                .map(|d| d.revision)
                .max()
                .unwrap_or(0);
            let newest = entries.iter().map(|e| e.revision).max().unwrap_or(0);
            if newest < stamped {
                continue;
            }
            running.retain(|(a, _), _| *a != app_id);
            for e in entries {
                let state = match (e.state, &e.image_digest) {
                    (DesiredState::Serve, Some(_)) => ObservedState::Serving,
                    (DesiredState::Paused, _) => ObservedState::Stopped,
                    _ => continue,
                };
                running.insert(
                    (app_id.clone(), e.release_number),
                    ObservedDeployment {
                        app_id: app_id.clone(),
                        release_number: e.release_number,
                        release_id: e.release_id.clone(),
                        source_commit: e.source_commit.clone(),
                        revision: e.revision,
                        state,
                        image_digest: e.image_digest.clone(),
                        message: None,
                    },
                );
            }
        }
        self.report(lab, target).await
    }

    async fn report(&self, lab: &Lab, target: Target) -> ObservedAck {
        report(lab, target, self.deployments(target)).await
    }
}

async fn report(lab: &Lab, target: Target, deployments: Vec<ObservedDeployment>) -> ObservedAck {
    let reply = lab
        .deployer(
            "POST",
            &format!("/deployer/v1/{}/observed", target.as_str()),
            token_for(target),
            Some(json!({ "deployments": deployments })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    data(reply.json())
}

/// Release `number` (already reviewed) goes live: promote, confirm, deployer serves it.
async fn go_live(lab: &Lab, cluster: &mut Cluster, slug: &str, number: u32) -> ReleaseView {
    let reply = lab
        .promote(slug, number, &format!("promote-{slug}-{number}"))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let pending: ConfirmationRequired = data(reply.json());
    lab.confirm(DEV_BOB_UPN, &conf_id(&pending.confirmation))
        .await;
    cluster.converge(lab, Target::Prod).await;
    let live = lab.release(slug, number).await;
    assert_eq!(live.prod.requested, RequestedState::Serve);
    assert_eq!(live.prod.observed, ObservedState::Serving);
    live
}

/// Adds `who` to production with both confirmations.
async fn add_prod_viewers(lab: &Lab, slug: &str, request_id: &str, who: &[&str]) {
    let resp = lab
        .access_ok(
            slug,
            json!({ "request_id": request_id, "scope": { "target": "prod" }, "add": who }),
        )
        .await;
    let pending = resp.pending.expect("confirmation");
    lab.confirm(DEV_BOB_UPN, &conf_id(&pending.confirmation))
        .await;
    lab.confirm(ERIN_UPN, &conf_id(&pending.also_required[0]))
        .await;
}

#[tokio::test]
async fn a_waiting_deployer_hears_of_a_release_at_once() {
    let lab = Lab::new().await;
    let slug = lab.create("Waiting").await.app.slug;
    lab.save(&slug, "s1", "TITLE = 'one'\n").await;
    let cursor = lab.desired(Target::Dev).await.cursor;
    let ask = |wait: u64| {
        let route = format!("/deployer/v1/dev/desired?since={cursor}&wait={wait}");
        let lab = &lab;
        async move {
            let auth = format!("Bearer {}", token_for(Target::Dev));
            let answer = lab
                .raw("GET", &route, &[("authorization", &auth)], Body::empty())
                .await;
            data::<DesiredResponse>(answer.json())
        }
    };
    let same = ask(0).await;
    assert_eq!((&same.cursor, same.deployments.len()), (&cursor, 0));
    let asked = std::time::Instant::now();
    let (heard, _) = tokio::join!(ask(20), async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        lab.deploy_ok(&slug, "d1").await;
    });
    assert!(asked.elapsed() < std::time::Duration::from_secs(10));
    assert_ne!(heard.cursor, cursor);
    assert_eq!(heard.deployments.len(), 1);
}

#[tokio::test]
async fn one_share_leaves_other_requests_and_a_removal_ends_them() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let created = lab.create("Sharing").await;
    let slug = created.app.slug.clone();
    lab.save(&slug, "s1", "TITLE = 'one'\n").await;
    lab.deploy_ok(&slug, "d1").await;
    lab.build_and_serve(&mut cluster, &slug, 1).await;
    let host = host_of(&lab.release(&slug, 1).await.dev.url);
    let review = json!({ "target": "review", "release": 1 });
    let ask = |id: &str, who: &str| json!({ "request_id": id, "scope": review, "add": [who] });
    let out = |id: &str, who: &str| json!({ "request_id": id, "scope": review, "remove": [who] });
    let asked = |r: AccessChangeResponse| conf_id(&r.pending.unwrap().confirmation);

    // Two shares and a publish wait together. Each link works, in any order.
    let carol = asked(lab.access_ok(&slug, ask("a1", DEV_CAROL_UPN)).await);
    let gus = asked(lab.access_ok(&slug, ask("a2", GUS_UPN)).await);
    let reply = lab.promote(&slug, 1, "p1").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let publish = lab.status(&slug).await.pending_confirmations;
    let publish = publish
        .iter()
        .find(|c| c.kind == agent_devbox_protocol::ConfirmationKind::Release)
        .unwrap()
        .id
        .clone();
    for id in [&carol, &gus, &publish] {
        lab.confirm(DEV_BOB_UPN, id).await;
    }
    for who in [DEV_CAROL_UPN, GUS_UPN] {
        assert_eq!(lab.view(who, &host).await, StatusCode::OK, "{who}");
    }

    // Carol has only the review. The live app, asked first, has nothing to take from her.
    let nothing = lab
        .access_ok(
            &slug,
            json!({ "request_id": "r0", "scope": { "target": "prod" }, "remove": [DEV_CAROL_UPN] }),
        )
        .await;
    assert!(nothing.removed.is_empty() && nothing.withdrawn.is_empty());
    let done = lab.access_ok(&slug, out("r1", DEV_CAROL_UPN)).await;
    assert_eq!(done.removed.len(), 1);
    assert_eq!(lab.view(DEV_CAROL_UPN, &host).await, StatusCode::FORBIDDEN);
    assert_eq!(lab.view(GUS_UPN, &host).await, StatusCode::OK);

    // Asked for again, and taken back before anyone confirms: the link lets nobody in.
    let again = asked(lab.access_ok(&slug, ask("a3", DEV_CAROL_UPN)).await);
    let done = lab.access_ok(&slug, out("r2", DEV_CAROL_UPN)).await;
    assert!(done.removed.is_empty());
    assert_eq!(done.withdrawn.len(), 1, "{done:?}");
    assert!(done.withdrawn[0].contains(DEV_CAROL_UPN), "{done:?}");
    assert!(lab.status(&slug).await.pending_confirmations.is_empty());
    let (page, form) = lab.confirm_page(DEV_BOB_UPN, &again).await;
    assert!(form.is_none(), "{}", page.text);
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &again).await.state,
        ConfirmationState::Superseded
    );
    assert_eq!(lab.view(DEV_CAROL_UPN, &host).await, StatusCode::FORBIDDEN);

    // Someone the directory does not know is a mistake, not nothing to do.
    let typo = lab.access(&slug, out("r3", "carrol@contoso.com")).await;
    assert!(!typo.status.is_success(), "{}", typo.text);
}

/// An app with release 1 built, reviewed and live in production.
async fn live_app(lab: &Lab, cluster: &mut Cluster, name: &str) -> (String, String) {
    let created = lab.create(name).await;
    let slug = created.app.slug.clone();
    lab.save(&slug, &format!("{slug}-s1"), "TITLE = 'one'\n")
        .await;
    lab.deploy_ok(&slug, &format!("{slug}-d1")).await;
    lab.build_and_serve(cluster, &slug, 1).await;
    go_live(lab, cluster, &slug, 1).await;
    (created.app.id, slug)
}

#[tokio::test]
async fn a_review_built_late_gets_a_revision_above_the_ones_applied() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let created = lab.create("Late Build").await;
    let slug = created.app.slug.clone();
    let one = lab.save(&slug, "s1", "TITLE = 'one'\n").await;
    lab.deploy_ok(&slug, "d1").await;
    lab.build_and_serve(&mut cluster, &slug, 1).await;
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    let r2 = lab.deploy_ok(&slug, "d2").await;
    // Release 3 is version one again. Its image exists, so the deployer stamps it at once.
    let r3 = lab.deploy(&slug, "d3", Some(&one)).await;
    assert_eq!(r3.status, StatusCode::OK, "{}", r3.text);
    cluster.converge(&lab, Target::Dev).await;
    let r3 = lab.release(&slug, 3).await;
    assert!(r3.dev.revision > r2.dev.revision);
    let stamped = cluster.stamped(Target::Dev, &created.app.id);
    assert_eq!(stamped, r3.dev.revision);

    // Release 2's build lands afterwards. The deployer refuses a first stamp below the
    // app's highest, so the review needs a revision above release 3's.
    lab.parts
        .host
        .set_build_state(&r2.release_id, BuildRunState::Succeeded);
    let tracked = lab.release(&slug, 2).await;
    let reply = lab.built(&tracked, &digest(2)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let r2 = lab.release(&slug, 2).await;
    assert!(
        r2.dev.revision > stamped,
        "release 2 at {} is not above the stamped {stamped}",
        r2.dev.revision
    );
    let entry = lab
        .desired(Target::Dev)
        .await
        .deployments
        .into_iter()
        .find(|d| d.release_number == 2)
        .unwrap();
    assert_eq!(entry.revision, r2.dev.revision);
    assert_eq!(entry.image_digest.as_deref(), Some(digest(2).as_str()));
    cluster.converge(&lab, Target::Dev).await;
    assert_eq!(
        lab.release(&slug, 2).await.dev.observed,
        ObservedState::Serving
    );
}

#[tokio::test]
async fn a_release_goes_from_a_save_to_review_to_production() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let created = lab.create("Ops Board").await;
    let slug = created.app.slug.clone();
    let repo_id = lab.repo_id(&created.app.id).await;
    let s1 = lab.save(&slug, "s1", "TITLE = 'one'\n").await;

    // deploy dev: release 1 of the saved head, review host on the dev domain.
    let r1 = lab.deploy_ok(&slug, "d1").await;
    assert_eq!(r1.number, 1);
    assert_eq!(r1.source_commit, s1);
    assert_eq!(r1.dev.requested, RequestedState::Serve);
    assert!(r1.dev.expires_at.is_some());
    let review = host_of(&r1.dev.url);
    assert!(
        review.starts_with(&format!("{slug}-r1-")) && review.ends_with(&format!(".{DEV_DOMAIN}")),
        "{review}"
    );
    assert_eq!(lab.parts.host.dispatches().len(), 1);
    assert_eq!(lab.parts.host.dispatches()[0].release_id, r1.release_id);
    // The same request again is the same release.
    let again = lab.deploy_ok(&slug, "d1").await;
    assert_eq!(again.release_id, r1.release_id);
    assert_eq!(lab.parts.host.dispatches().len(), 1);

    // Until the run succeeds, desired dev carries no build and no digest.
    let desired = lab.desired(Target::Dev).await;
    let entry = &desired.deployments[0];
    assert!(entry.build.is_none() && entry.image_digest.is_none());
    assert_eq!(entry.state, DesiredState::Serve);

    // Promote before the build is ready.
    let reply = lab.promote(&slug, 1, "p0").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.reason().as_deref(), Some(reasons::BUILD_NOT_READY));

    lab.parts
        .host
        .set_build_state(&r1.release_id, BuildRunState::Succeeded);
    let tracked = lab.release(&slug, 1).await;
    assert!(tracked.build_run_id.is_some());
    let desired = lab.desired(Target::Dev).await;
    let build = desired.deployments[0].build.clone().expect("build ref");
    assert_eq!(build.release_id, r1.release_id);
    let reply = lab.built(&tracked, &digest(1)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let built: ReleaseView = data(reply.json());
    assert_eq!(built.build, BuildStatus::Built);
    assert_eq!(built.image_digest.as_deref(), Some(digest(1).as_str()));

    // Built, but nobody has seen it: promote is refused.
    let reply = lab.promote(&slug, 1, "p1").await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text);
    assert_eq!(reply.reason().as_deref(), Some(reasons::NOT_REVIEWED));

    cluster.converge(&lab, Target::Dev).await;
    assert_eq!(
        lab.release(&slug, 1).await.dev.observed,
        ObservedState::Serving
    );

    // The owner sees the review; another person does not; an added reviewer does only
    // once the owner confirmed on the portal.
    assert_eq!(lab.view(DEV_BOB_UPN, &review).await, StatusCode::OK);
    assert_eq!(
        lab.view(DEV_CAROL_UPN, &review).await,
        StatusCode::FORBIDDEN
    );
    let added = lab
        .access_ok(
            &slug,
            json!({
                "request_id": "a1",
                "scope": { "target": "review", "release": 1 },
                "add": [DEV_CAROL_UPN],
            }),
        )
        .await;
    let pending = added.pending.expect("owner confirmation");
    assert!(pending.also_required.is_empty());
    assert_eq!(pending.confirmation.state, ConfirmationState::Pending);
    assert!(pending.confirmation.url.starts_with(PORTAL));
    assert_eq!(
        lab.view(DEV_CAROL_UPN, &review).await,
        StatusCode::FORBIDDEN
    );
    lab.confirm(DEV_BOB_UPN, &conf_id(&pending.confirmation))
        .await;
    assert_eq!(lab.view(DEV_CAROL_UPN, &review).await, StatusCode::OK);
    let check: AccessCheckResponse = lab
        .ok(
            "GET",
            &format!(
                "/api/v1/apps/{slug}/access/check?principal={}&target=review&release=1",
                enc(DEV_CAROL_UPN)
            ),
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert!(check.allowed);
    assert_eq!(check.via, vec!["direct grant".to_string()]);
    // Review grants are for named people only.
    let reply = lab
        .access(
            &slug,
            json!({
                "request_id": "a2",
                "scope": { "target": "review", "release": 1 },
                "add": [VIEWERS_NAME],
            }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text);
    // An unresolvable name fails the whole request and is named.
    let reply = lab
        .access(
            &slug,
            json!({
                "request_id": "a3",
                "scope": { "target": "review", "release": 1 },
                "add": [GUS_UPN, "nobody@contoso.com"],
            }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(reply.text.contains("nobody@contoso.com"), "{}", reply.text);

    // Promote: a confirmation for the owner, bound to the digest; the page shows it.
    let reply = lab.promote(&slug, 1, "p2").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let pending: ConfirmationRequired = data(reply.json());
    let id = conf_id(&pending.confirmation);
    let (page, csrf) = lab.confirm_page(DEV_BOB_UPN, &id).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text.contains(&digest(1)[..19]), "{}", page.text);
    assert!(page.text.contains(&s1[..12]), "{}", page.text);
    assert!(csrf.is_some());
    // Nothing changes on prod before the owner confirms.
    assert!(lab.desired(Target::Prod).await.deployments.is_empty());
    lab.confirm(DEV_BOB_UPN, &id).await;
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &id).await.state,
        ConfirmationState::Confirmed
    );

    let desired = lab.desired(Target::Prod).await;
    assert_eq!(desired.deployments.len(), 1);
    let prod = &desired.deployments[0];
    assert_eq!(prod.state, DesiredState::Serve);
    assert_eq!(prod.release_number, 1);
    assert_eq!(prod.host, prod_host(&slug));
    assert_eq!(prod.image_digest.as_deref(), Some(digest(1).as_str()));
    assert!(prod.build.is_none());

    // The prod deployer serves it: main advances and the repository is stamped.
    assert_ne!(
        lab.parts
            .host
            .read_ref(repo_id, RELEASED_BRANCH)
            .await
            .unwrap(),
        Some(s1.clone())
    );
    cluster.converge(&lab, Target::Prod).await;
    assert_eq!(
        lab.parts
            .host
            .read_ref(repo_id, RELEASED_BRANCH)
            .await
            .unwrap(),
        Some(s1.clone())
    );
    let status = lab.status(&slug).await;
    assert_eq!(status.live.as_ref().map(|l| l.number), Some(1));
    assert!(
        status.summary.contains("Release 1 is live at https://"),
        "{}",
        status.summary
    );
    assert!(!status.draft.ahead_of_latest_release);

    // Production: owner yes, others no.
    let prod = prod_host(&slug);
    assert_eq!(lab.view(DEV_BOB_UPN, &prod).await, StatusCode::OK);
    assert_eq!(lab.view(DEV_CAROL_UPN, &prod).await, StatusCode::FORBIDDEN);

    // A later save becomes release 2 while release 1 stays live.
    let s2 = lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    assert!(lab.status(&slug).await.draft.ahead_of_latest_release);
    let r2 = lab.deploy_ok(&slug, "d2").await;
    assert_eq!(r2.number, 2);
    assert_eq!(r2.source_commit, s2);
    assert_ne!(host_of(&r2.dev.url), review);
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    let status = lab.status(&slug).await;
    assert_eq!(status.live.as_ref().map(|l| l.number), Some(1));
    assert_eq!(
        status.reviews.iter().map(|r| r.number).collect::<Vec<_>>(),
        vec![2, 1]
    );
    let list: ReleaseListResponse = lab
        .ok(
            "GET",
            &format!("/api/v1/apps/{slug}/releases"),
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(list.releases.len(), 2);
    // Releases are the owner's: another person cannot list them.
    let reply = lab
        .json(
            "GET",
            &format!("/api/v1/apps/{slug}/releases"),
            DEV_CAROL_UPN,
            None,
        )
        .await;
    assert!(reply.status == StatusCode::NOT_FOUND || reply.status == StatusCode::FORBIDDEN);

    // Reviews expire: the periodic pass stops them and drops their grants.
    let later =
        Utc::now() + chrono::Duration::hours(agent_devbox_protocol::limits::REVIEW_TTL_HOURS + 1);
    let tick = apps_tick(&lab.state, later).await;
    assert_eq!(tick.reviews_stopped, 2);
    let desired = lab.desired(Target::Dev).await;
    assert!(
        desired
            .deployments
            .iter()
            .all(|d| d.state == DesiredState::Absent),
        "{desired:?}"
    );
    let grants = lab.parts.apps.list_grants(&created.app.id).await.unwrap();
    assert!(grants.is_empty(), "{grants:?}");
}

#[tokio::test]
async fn one_build_per_commit_evidence_must_match_and_failed_builds_cannot_ship() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let created = lab.create("Builder").await;
    let slug = created.app.slug.clone();
    let s1 = lab.save(&slug, "s1", "TITLE = 'one'\n").await;
    let r1 = lab.deploy_ok(&slug, "d1").await;
    lab.parts
        .host
        .set_build_state(&r1.release_id, BuildRunState::Succeeded);
    let tracked = lab.release(&slug, 1).await;

    // Evidence that does not match the recorded run is refused and changes nothing.
    let desired = lab.desired(Target::Dev).await;
    let build = desired.deployments[0].build.clone().unwrap();
    let forged = json!({
        "outcome": "imported",
        "app_id": tracked.app_id,
        "release_id": tracked.release_id,
        "image_digest": digest(1),
        "evidence": {
            "app_id": tracked.app_id,
            "release_id": tracked.release_id,
            "repo_id": lab.repo_id(&created.app.id).await,
            "source_commit": "0".repeat(40),
            "recipe_version": "1",
            "pipeline_commit": "f".repeat(40),
            "run_id": build.run_id + 1,
            "run_attempt": build.run_attempt,
            "image_tar_sha256": "e".repeat(64),
        },
    });
    let reply = lab
        .deployer(
            "POST",
            "/deployer/v1/dev/built",
            DEV_DEPLOYER,
            Some(forged.clone()),
        )
        .await;
    assert!(reply.status.is_client_error(), "{}", reply.text);
    assert_eq!(lab.release(&slug, 1).await.build, BuildStatus::Running);
    // Only the dev deployer reports builds, with its own credential.
    let reply = lab
        .deployer(
            "POST",
            "/deployer/v1/prod/built",
            PROD_DEPLOYER,
            Some(forged.clone()),
        )
        .await;
    assert!(reply.status.is_client_error());
    let reply = lab
        .deployer(
            "POST",
            "/deployer/v1/dev/built",
            PROD_DEPLOYER,
            Some(forged),
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let reply = lab
        .deployer("GET", "/deployer/v1/prod/desired", DEV_DEPLOYER, None)
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let audit = lab.parts.store.list_audit_events(100).await.unwrap();
    assert!(audit
        .iter()
        .any(|e| e.action == "app.release.built" && !e.allowed));

    let reply = lab.built(&tracked, &digest(1)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);

    // A second release of the same commit reuses the image: no second build.
    let r2 = lab.deploy_ok(&slug, "d2").await;
    assert_eq!(r2.source_commit, s1);
    assert_eq!(r2.build, BuildStatus::Built);
    assert_eq!(r2.image_digest.as_deref(), Some(digest(1).as_str()));
    assert_eq!(lab.parts.host.dispatches().len(), 1);
    let desired = lab.desired(Target::Dev).await;
    let entry = desired
        .deployments
        .iter()
        .find(|d| d.release_number == 2)
        .unwrap();
    assert!(entry.build.is_none());
    assert_eq!(entry.image_digest.as_deref(), Some(digest(1).as_str()));
    cluster.converge(&lab, Target::Dev).await;

    // A commit outside the draft history is refused.
    let reply = lab.deploy(&slug, "d3", Some(&"0".repeat(40))).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text);

    // A failed run fails the release; promoting it says so.
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    let r3 = lab.deploy_ok(&slug, "d4").await;
    assert_eq!(r3.number, 3);
    assert_eq!(lab.parts.host.dispatches().len(), 2);
    lab.parts
        .host
        .set_build_state(&r3.release_id, BuildRunState::Failed);
    let failed = lab.release(&slug, 3).await;
    assert_eq!(failed.build, BuildStatus::Failed);
    assert!(failed.build_message.is_some());
    let reply = lab.promote(&slug, 3, "p3").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.reason().as_deref(), Some(reasons::BUILD_FAILED));
    // A failed dev entry carries neither a build nor a digest.
    let desired = lab.desired(Target::Dev).await;
    let entry = desired
        .deployments
        .iter()
        .find(|d| d.release_number == 3)
        .unwrap();
    assert!(entry.build.is_none() && entry.image_digest.is_none());

    // An import failure reported by the dev deployer also fails the release.
    lab.save(&slug, "s3", "TITLE = 'three'\n").await;
    let r4 = lab.deploy_ok(&slug, "d5").await;
    lab.parts
        .host
        .set_build_state(&r4.release_id, BuildRunState::Succeeded);
    lab.release(&slug, 4).await;
    let reply = lab
        .deployer(
            "POST",
            "/deployer/v1/dev/built",
            DEV_DEPLOYER,
            Some(json!({
                "outcome": "failed",
                "app_id": r4.app_id,
                "release_id": r4.release_id,
                "message": "image.tar digest mismatch",
            })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let r4 = lab.release(&slug, 4).await;
    assert_eq!(r4.build, BuildStatus::Failed);
    assert!(r4
        .build_message
        .unwrap()
        .contains("image.tar digest mismatch"));
}

#[tokio::test]
async fn confirmations_refuse_forgery_replay_expiry_and_drift() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (_app_id, slug) = live_app(&lab, &mut cluster, "Guarded").await;
    // Nobody but the owner is let in by publishing, and the next step says so.
    let next = lab.status(&slug).await.next_action;
    assert!(
        next.contains("Only the owner can open the live app"),
        "{next}"
    );
    let review = |n: u32| json!({ "target": "review", "release": n });

    // Gus is a reviewer.
    let resp = lab
        .access_ok(
            &slug,
            json!({ "request_id": "g1", "scope": review(1), "add": [GUS_UPN] }),
        )
        .await;
    lab.confirm(DEV_BOB_UPN, &conf_id(&resp.pending.unwrap().confirmation))
        .await;

    let resp = lab
        .access_ok(
            &slug,
            json!({ "request_id": "c1", "scope": review(1), "add": [DEV_CAROL_UPN] }),
        )
        .await;
    let id = conf_id(&resp.pending.unwrap().confirmation);
    let (page, token) = lab.confirm_page(DEV_BOB_UPN, &id).await;
    assert_eq!(page.status, StatusCode::OK);
    let token = token.unwrap();
    let csrf_cookie = page.header("set-cookie").unwrap();
    assert!(
        csrf_cookie.contains("Secure")
            && csrf_cookie.contains("HttpOnly")
            && csrf_cookie.contains("SameSite=Strict")
    );
    assert!(
        csrf_cookie.starts_with(&format!("{}=", csrf_name(&id))) && !csrf_cookie.contains("Domain")
    );

    // Another person cannot see it or decide it.
    let (other, other_token) = lab.confirm_page(DEV_CAROL_UPN, &id).await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    assert!(other_token.is_none());
    let reply = lab
        .post_decision(
            DEV_CAROL_UPN,
            &id,
            "confirm",
            Some(&token),
            Some(&token),
            Some(PORTAL),
            Some("same-origin"),
        )
        .await;
    assert!(reply.status == StatusCode::FORBIDDEN || reply.status == StatusCode::NOT_FOUND);
    // An administrator may look but not decide.
    let (admin, admin_token) = lab.confirm_page(DEV_DANA_UPN, &id).await;
    assert_eq!(admin.status, StatusCode::OK);
    assert!(admin_token.is_none() && !admin.text.contains("<form"));
    // Missing token, missing cookie, wrong token, token minted for someone else.
    for (cookie, field) in [
        (Some(token.as_str()), None),
        (None, Some(token.as_str())),
        (Some("1.00"), Some("1.00")),
    ] {
        let reply = lab
            .post_decision(
                DEV_BOB_UPN,
                &id,
                "confirm",
                cookie,
                field,
                Some(PORTAL),
                Some("same-origin"),
            )
            .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text);
    }
    let (_, other_conf_token) = {
        let resp = lab
            .access_ok(
                &slug,
                json!({ "request_id": "c2", "scope": review(1), "add": [FRANK_UPN] }),
            )
            .await;
        lab.confirm_page(DEV_BOB_UPN, &conf_id(&resp.pending.unwrap().confirmation))
            .await
    };
    let other_conf_token = other_conf_token.unwrap();
    let reply = lab
        .post_decision(
            DEV_BOB_UPN,
            &id,
            "confirm",
            Some(&other_conf_token),
            Some(&other_conf_token),
            Some(PORTAL),
            Some("same-origin"),
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    // Cross-site posts.
    for (origin, site) in [
        (Some("https://evil.example.org"), Some("same-origin")),
        (None, Some("same-origin")),
        (Some(PORTAL), Some("cross-site")),
        (Some(PORTAL), Some("same-site")),
    ] {
        let reply = lab
            .post_decision(
                DEV_BOB_UPN,
                &id,
                "confirm",
                Some(&token),
                Some(&token),
                origin,
                site,
            )
            .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{origin:?} {site:?}");
    }
    // No JSON route decides.
    for method in ["POST", "PUT", "PATCH"] {
        let reply = lab
            .json(
                method,
                &format!("/api/v1/confirmations/{id}"),
                DEV_BOB_UPN,
                Some(json!({ "decision": "confirm" })),
            )
            .await;
        assert!(!reply.status.is_success(), "{method}");
    }
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &id).await.state,
        ConfirmationState::Pending
    );

    // The audience changed in between: removing Gus bumps the access revision.
    lab.access_ok(
        &slug,
        json!({ "request_id": "r1", "scope": review(1), "remove": [GUS_UPN] }),
    )
    .await;
    let reply = lab
        .post_decision(
            DEV_BOB_UPN,
            &id,
            "confirm",
            Some(&token),
            Some(&token),
            Some(PORTAL),
            Some("same-origin"),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text);
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &id).await.state,
        ConfirmationState::Superseded
    );
    assert_eq!(
        lab.view(
            DEV_CAROL_UPN,
            &host_of(&lab.release(&slug, 1).await.dev.url)
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // Expired.
    let resp = lab
        .access_ok(
            &slug,
            json!({ "request_id": "c3", "scope": review(1), "add": [DEV_CAROL_UPN] }),
        )
        .await;
    let id = conf_id(&resp.pending.unwrap().confirmation);
    let (_, token) = lab.confirm_page(DEV_BOB_UPN, &id).await;
    let token = token.unwrap();
    sqlx::query("UPDATE confirmations SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(&id)
        .execute(lab.parts.store.pool())
        .await
        .unwrap();
    let reply = lab
        .post_decision(
            DEV_BOB_UPN,
            &id,
            "confirm",
            Some(&token),
            Some(&token),
            Some(PORTAL),
            Some("same-origin"),
        )
        .await;
    assert_eq!(reply.status, StatusCode::GONE, "{}", reply.text);
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &id).await.state,
        ConfirmationState::Expired
    );

    // Replay: the second post of a decided confirmation does nothing.
    let resp = lab
        .access_ok(
            &slug,
            json!({ "request_id": "c4", "scope": review(1), "add": [DEV_CAROL_UPN] }),
        )
        .await;
    let id = conf_id(&resp.pending.unwrap().confirmation);
    let (_, token) = lab.confirm_page(DEV_BOB_UPN, &id).await;
    let token = token.unwrap();
    let send = || {
        lab.post_decision(
            DEV_BOB_UPN,
            &id,
            "confirm",
            Some(&token),
            Some(&token),
            Some(PORTAL),
            Some("same-origin"),
        )
    };
    assert_eq!(send().await.status, StatusCode::OK);
    assert_eq!(send().await.status, StatusCode::CONFLICT);
    let reject = lab
        .post_decision(
            DEV_BOB_UPN,
            &id,
            "reject",
            Some(&token),
            Some(&token),
            Some(PORTAL),
            Some("same-origin"),
        )
        .await;
    assert_eq!(reject.status, StatusCode::CONFLICT);
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &id).await.state,
        ConfirmationState::Confirmed
    );

    // Production: owner and approver both, in either order; neither can do the other's.
    let prod = prod_host(&slug);
    let resp = lab
        .access_ok(
            &slug,
            json!({ "request_id": "p1", "scope": { "target": "prod" }, "add": [DEV_CAROL_UPN] }),
        )
        .await;
    let pending = resp.pending.unwrap();
    assert_eq!(pending.also_required.len(), 1);
    let owner_id = conf_id(&pending.confirmation);
    let approver_id = conf_id(&pending.also_required[0]);
    // The owner sees the approval but cannot decide it.
    let (page, owner_token) = lab.confirm_page(DEV_BOB_UPN, &approver_id).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(owner_token.is_none() && !page.text.contains("<form"));
    let (_, token) = lab.confirm_page(DEV_BOB_UPN, &owner_id).await;
    let token = token.unwrap();
    let reply = lab
        .post_decision(
            DEV_BOB_UPN,
            &approver_id,
            "confirm",
            Some(&token),
            Some(&token),
            Some(PORTAL),
            Some("same-origin"),
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text);
    // The approval page shows the audience and the data mode, nothing about code.
    let (page, _) = lab.confirm_page(ERIN_UPN, &approver_id).await;
    assert!(page.text.contains("Carol Analyst") && page.text.contains("synthetic"));
    assert!(!page.text.contains("sha256:") && !page.text.contains("Commit"));
    // The approver cannot do the owner's part.
    let (page, none) = lab.confirm_page(ERIN_UPN, &owner_id).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(none.is_none());

    lab.confirm(ERIN_UPN, &approver_id).await;
    assert_eq!(lab.view(DEV_CAROL_UPN, &prod).await, StatusCode::FORBIDDEN);
    lab.confirm(DEV_BOB_UPN, &owner_id).await;
    assert_eq!(lab.view(DEV_CAROL_UPN, &prod).await, StatusCode::OK);
    let list: agent_devbox_protocol::AccessListResponse = lab
        .ok(
            "GET",
            &format!("/api/v1/apps/{slug}/access"),
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert!(list
        .grants
        .iter()
        .any(|g| g.principal_id == DEV_CAROL_PRINCIPAL_ID
            && g.scope == agent_devbox_protocol::AccessScope::Prod));

    // An approver who owns the app cannot approve their own audience.
    let lab2 =
        Lab::with(|s| s.approver_group = Some(agent_devbox_server::auth::DEV_GROUP_FI_ID.into()))
            .await;
    let mut cluster2 = Cluster::default();
    let (_, slug2) = live_app(&lab2, &mut cluster2, "Self Approved").await;
    let resp = lab2
        .access_ok(
            &slug2,
            json!({ "request_id": "p1", "scope": { "target": "prod" }, "add": [GUS_UPN] }),
        )
        .await;
    let approval = conf_id(&resp.pending.unwrap().also_required[0]);
    let (page, token) = lab2.confirm_page(DEV_BOB_UPN, &approval).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(token.is_none());
}

#[tokio::test]
async fn revocation_takes_effect_at_the_next_request() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (_app_id, slug) = live_app(&lab, &mut cluster, "Revoker").await;
    let prod = prod_host(&slug);
    // Carol is in the viewers group too.
    lab.parts
        .dev_dir
        .set_groups(
            DEV_CAROL_PRINCIPAL_ID,
            vec![agent_devbox_protocol::GroupRef {
                id: VIEWERS_GROUP.into(),
                name: VIEWERS_NAME.into(),
            }],
        )
        .await;
    lab.cache.invalidate_principal(DEV_CAROL_PRINCIPAL_ID).await;
    add_prod_viewers(&lab, &slug, "v1", &[GUS_UPN, DEV_CAROL_UPN, VIEWERS_NAME]).await;
    let gus = lab.gateway_session(GUS_UPN, &prod).await;
    let carol = lab.gateway_session(DEV_CAROL_UPN, &prod).await;
    let frank = lab.gateway_session(FRANK_UPN, &prod).await;
    for s in [&gus, &carol, &frank] {
        assert_eq!(
            lab.authz(&prod, Some(s), "GET").await.status,
            StatusCode::OK
        );
    }

    // Removal needs no confirmation and applies to the very next request.
    let resp = lab
        .access_ok(&slug, json!({ "request_id": "r1", "scope": { "target": "prod" }, "remove": [GUS_UPN, DEV_CAROL_UPN] }))
        .await;
    assert_eq!(resp.removed.len(), 2);
    assert!(resp.pending.is_none());
    assert_eq!(
        lab.authz(&prod, Some(&gus), "GET").await.status,
        StatusCode::FORBIDDEN
    );
    // Carol is still in through the group, and the response says so.
    assert_eq!(resp.still_allowed_via.len(), 1, "{resp:?}");
    assert_eq!(
        resp.still_allowed_via[0].principal_id,
        DEV_CAROL_PRINCIPAL_ID
    );
    assert!(resp.still_allowed_via[0]
        .via
        .iter()
        .any(|v| v.contains(VIEWERS_NAME)));
    assert_eq!(
        lab.authz(&prod, Some(&carol), "GET").await.status,
        StatusCode::OK
    );

    // Leaving the group in the directory: cached for at most the cache bound, then denied.
    lab.parts
        .dev_dir
        .remove_group(DEV_CAROL_PRINCIPAL_ID, VIEWERS_GROUP)
        .await;
    assert_eq!(
        lab.authz(&prod, Some(&carol), "GET").await.status,
        StatusCode::OK
    );
    lab.cache.invalidate_principal(DEV_CAROL_PRINCIPAL_ID).await;
    assert_eq!(
        lab.authz(&prod, Some(&carol), "GET").await.status,
        StatusCode::FORBIDDEN
    );

    // A disabled account is denied even with a valid session and a live grant.
    lab.parts.dev_dir.set_enabled(FRANK_ID, false).await;
    lab.cache.invalidate_principal(FRANK_ID).await;
    assert_eq!(
        lab.authz(&prod, Some(&frank), "GET").await.status,
        StatusCode::FORBIDDEN
    );

    // access check explains in words.
    let check: AccessCheckResponse = lab
        .ok(
            "GET",
            &format!(
                "/api/v1/apps/{slug}/access/check?principal={}&target=prod",
                enc(GUS_UPN)
            ),
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert!(!check.allowed);
    assert!(!check.via.is_empty());
    // Administrators and approvers get no view by their role.
    assert_eq!(lab.view(DEV_DANA_UPN, &prod).await, StatusCode::FORBIDDEN);
    assert_eq!(lab.view(ERIN_UPN, &prod).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn rollback_switches_production_and_restores_no_access() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Roller").await;
    let repo_id = lab
        .parts
        .apps
        .get_app(&app_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;
    let prod = prod_host(&slug);
    let r1_commit = lab.release(&slug, 1).await.source_commit;
    add_prod_viewers(&lab, &slug, "v1", &[GUS_UPN]).await;
    assert_eq!(lab.view(GUS_UPN, &prod).await, StatusCode::OK);

    let s2 = lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    lab.deploy_ok(&slug, "d2").await;
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    let live2 = go_live(&lab, &mut cluster, &slug, 2).await;
    assert_eq!(
        lab.release(&slug, 1).await.prod.requested,
        RequestedState::Stopped
    );
    assert_eq!(
        lab.parts
            .host
            .read_ref(repo_id, RELEASED_BRANCH)
            .await
            .unwrap(),
        Some(s2.clone())
    );
    lab.access_ok(
        &slug,
        json!({ "request_id": "r1", "scope": { "target": "prod" }, "remove": [GUS_UPN] }),
    )
    .await;

    // Rollback defaults to the last release that served healthily, and needs the owner.
    let reply = lab
        .json(
            "POST",
            &format!("/api/v1/apps/{slug}/rollback"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": "rb1" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let pending: ConfirmationRequired = data(reply.json());
    assert_eq!(
        pending.confirmation.kind,
        agent_devbox_protocol::ConfirmationKind::Rollback
    );
    assert_eq!(
        lab.desired(Target::Prod)
            .await
            .deployments
            .iter()
            .find(|d| d.state == DesiredState::Serve)
            .unwrap()
            .release_number,
        2
    );
    lab.confirm(DEV_BOB_UPN, &conf_id(&pending.confirmation))
        .await;
    let desired = lab.desired(Target::Prod).await;
    let serve = desired
        .deployments
        .iter()
        .find(|d| d.state == DesiredState::Serve)
        .unwrap();
    assert_eq!(serve.release_number, 1);
    assert!(serve.revision > live2.prod.revision);
    cluster.converge(&lab, Target::Prod).await;
    let status = lab.status(&slug).await;
    assert_eq!(status.live.as_ref().map(|l| l.number), Some(1));
    // Access removed after release 1 stays removed; main never moves backwards.
    assert_eq!(lab.view(GUS_UPN, &prod).await, StatusCode::FORBIDDEN);
    assert_eq!(
        lab.parts
            .host
            .read_ref(repo_id, RELEASED_BRANCH)
            .await
            .unwrap(),
        Some(s2.clone())
    );
    // No later work: the draft gains a checkpoint with release 1's tree.
    let draft = lab
        .parts
        .host
        .read_ref(repo_id, DRAFT_BRANCH)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(draft, s2);
    assert_eq!(
        lab.parts.host.read_tree(repo_id, &draft).await.unwrap(),
        lab.parts.host.read_tree(repo_id, &r1_commit).await.unwrap()
    );
    let history: AppHistoryResponse = lab
        .ok(
            "GET",
            &format!("/api/v1/apps/{slug}/history?limit=1"),
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(
        history.checkpoints[0].message.lines().next(),
        Some("Start from release 1 after rollback")
    );

    // With later work on the draft, rollback leaves it and status asks what to do.
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Keeper").await;
    let repo_id = lab
        .parts
        .apps
        .get_app(&app_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    lab.deploy_ok(&slug, "d2").await;
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    go_live(&lab, &mut cluster, &slug, 2).await;
    let s3 = lab.save(&slug, "s3", "TITLE = 'three'\n").await;
    let reply = lab
        .json(
            "POST",
            &format!("/api/v1/apps/{slug}/rollback"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": "rb1", "to": 1 })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let pending: ConfirmationRequired = data(reply.json());
    lab.confirm(DEV_BOB_UPN, &conf_id(&pending.confirmation))
        .await;
    assert_eq!(
        lab.parts
            .host
            .read_ref(repo_id, DRAFT_BRANCH)
            .await
            .unwrap(),
        Some(s3)
    );
    let status = lab.status(&slug).await;
    assert!(
        status.next_action.contains("start from release 1"),
        "{}",
        status.next_action
    );
    // Unknown target release.
    let reply = lab
        .json(
            "POST",
            &format!("/api/v1/apps/{slug}/rollback"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": "rb2", "to": 9 })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.text);
}

#[tokio::test]
async fn a_rollback_checkpoint_that_fails_leaves_the_question() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Unlucky").await;
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    lab.deploy_ok(&slug, "d2").await;
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    go_live(&lab, &mut cluster, &slug, 2).await;
    let reply = lab
        .json(
            "POST",
            &format!("/api/v1/apps/{slug}/rollback"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": "rb1", "to": 1 })),
        )
        .await;
    let pending: ConfirmationRequired = data(reply.json());
    lab.parts.host.delete_repo(lab.repo_id(&app_id).await);
    lab.confirm(DEV_BOB_UPN, &conf_id(&pending.confirmation))
        .await;
    let app = lab.parts.apps.get_app(&app_id).await.unwrap().unwrap();
    assert_eq!(app.rollback_prompt.map(|p| p.release), Some(1));
}

#[tokio::test]
async fn pause_stops_everything_and_resume_restores_it() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Pausable").await;
    let prod = prod_host(&slug);
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    lab.deploy_ok(&slug, "d2").await;
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    let reply = lab.promote(&slug, 2, "p2").await;
    let pending: ConfirmationRequired = data(reply.json());
    let promote_id = conf_id(&pending.confirmation);
    let before_prod = lab.desired(Target::Prod).await.deployments[0].revision;
    let before_dev = lab
        .desired(Target::Dev)
        .await
        .deployments
        .iter()
        .map(|d| d.revision)
        .max()
        .unwrap();
    let owner = lab.gateway_session(DEV_BOB_UPN, &prod).await;
    assert_eq!(
        lab.authz(&prod, Some(&owner), "GET").await.status,
        StatusCode::OK
    );

    // Only administrators pause.
    let reply = lab
        .json(
            "POST",
            &format!("/api/v1/admin/apps/{slug}/pause"),
            DEV_BOB_UPN,
            Some(json!({ "reason": "audit" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let row: AdminAppRow = lab
        .ok(
            "POST",
            &format!("/api/v1/admin/apps/{slug}/pause"),
            DEV_DANA_UPN,
            Some(json!({ "reason": "data review" })),
        )
        .await;
    assert_eq!(row.app.state, agent_devbox_protocol::AppState::Paused);

    assert_eq!(
        lab.authz(&prod, Some(&owner), "GET").await.status,
        StatusCode::FORBIDDEN
    );
    let desired = lab.desired(Target::Prod).await;
    assert!(
        desired
            .deployments
            .iter()
            .all(|d| d.state == DesiredState::Paused && d.revision > before_prod),
        "{desired:?}"
    );
    let desired = lab.desired(Target::Dev).await;
    assert!(
        desired
            .deployments
            .iter()
            .all(|d| d.state == DesiredState::Paused && d.revision > before_dev),
        "{desired:?}"
    );
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &promote_id).await.state,
        ConfirmationState::Superseded
    );
    for reply in [
        lab.deploy(&slug, "d3", None).await,
        lab.promote(&slug, 2, "p3").await,
        lab.json(
            "POST",
            &format!("/api/v1/apps/{slug}/rollback"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": "rb" })),
        )
        .await,
        lab.access(
            &slug,
            json!({ "request_id": "a1", "scope": { "target": "prod" }, "add": [GUS_UPN] }),
        )
        .await,
    ] {
        assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text);
        assert_eq!(reply.reason().as_deref(), Some(reasons::APP_PAUSED));
    }
    // Saving still works.
    lab.save(&slug, "s3", "TITLE = 'three'\n").await;
    let status = lab.status(&slug).await;
    assert!(
        status.next_action.contains("administrator"),
        "{}",
        status.next_action
    );
    cluster.converge(&lab, Target::Prod).await;

    // The admin page lists it with a resume form; resuming through the form works.
    let page = lab
        .raw(
            "GET",
            "/portal/admin",
            &[("x-dev-user", DEV_DANA_UPN)],
            Body::empty(),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text.contains("paused: data review"), "{}", page.text);
    assert!(page
        .text
        .contains(&format!("/portal/admin/apps/{slug}/resume")));
    let token = csrf_from(
        &page.header("set-cookie").unwrap(),
        &csrf_name("portal-admin"),
    )
    .unwrap();
    let not_admin = lab
        .raw(
            "GET",
            "/portal/admin",
            &[("x-dev-user", DEV_BOB_UPN)],
            Body::empty(),
        )
        .await;
    assert_eq!(not_admin.status, StatusCode::FORBIDDEN);
    let cookie = format!("{}={token}", csrf_name("portal-admin"));
    let form = format!("csrf={token}");
    let cross = lab
        .raw(
            "POST",
            &format!("/portal/admin/apps/{slug}/resume"),
            &[
                ("x-dev-user", DEV_DANA_UPN),
                ("cookie", &cookie),
                ("origin", "https://evil.example.org"),
                ("content-type", "application/x-www-form-urlencoded"),
            ],
            Body::from(form.clone()),
        )
        .await;
    assert_eq!(cross.status, StatusCode::FORBIDDEN);
    let resumed = lab
        .raw(
            "POST",
            &format!("/portal/admin/apps/{slug}/resume"),
            &[
                ("x-dev-user", DEV_DANA_UPN),
                ("cookie", &cookie),
                ("origin", PORTAL),
                ("sec-fetch-site", "same-origin"),
                ("sec-fetch-mode", "navigate"),
                ("sec-fetch-user", "?1"),
                ("sec-fetch-dest", "document"),
                ("content-type", "application/x-www-form-urlencoded"),
            ],
            Body::from(form),
        )
        .await;
    assert_eq!(resumed.status, StatusCode::SEE_OTHER, "{}", resumed.text);

    let app = lab.parts.apps.get_app(&app_id).await.unwrap().unwrap();
    assert_eq!(app.state, agent_devbox_protocol::AppState::Active);
    let desired = lab.desired(Target::Prod).await;
    let serve = desired
        .deployments
        .iter()
        .find(|d| d.state == DesiredState::Serve)
        .unwrap();
    assert_eq!(serve.release_number, 1);
    assert!(serve.revision > before_prod + 1);
    cluster.converge(&lab, Target::Prod).await;
    assert_eq!(
        lab.authz(&prod, Some(&owner), "GET").await.status,
        StatusCode::OK
    );
    // The superseded promote must be asked for again.
    let reply = lab.promote(&slug, 2, "p4").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
}

#[tokio::test]
async fn stale_and_unknown_reports_are_counted_and_never_adopted() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Reporter").await;
    let mut deployments = cluster.deployments(Target::Prod);
    let live = deployments[0].clone();
    deployments[0].revision = 0;
    deployments[0].state = ObservedState::Failed;
    deployments.push(ObservedDeployment {
        app_id: "zz0000000000".into(),
        release_number: 7,
        release_id: "unknownrelease".into(),
        source_commit: "1".repeat(40),
        revision: 3,
        state: ObservedState::Serving,
        image_digest: Some(digest(7)),
        message: None,
    });
    let ack = report(&lab, Target::Prod, deployments).await;
    assert_eq!(ack.stale, 1);
    // The stale entry changed nothing.
    let r1 = lab.release(&slug, 1).await;
    assert_eq!(r1.prod.observed, ObservedState::Serving);
    assert_eq!(r1.prod.revision, live.revision);
    // The unknown one is listed for administrators, not adopted.
    let list: Value = lab
        .ok("GET", "/api/v1/admin/apps", DEV_DANA_UPN, None)
        .await;
    let unknown = list["needs_reconcile"].as_array().unwrap();
    assert_eq!(unknown.len(), 1, "{list}");
    assert_eq!(unknown[0]["app_id"], "zz0000000000");
    assert!(lab
        .parts
        .apps
        .get_app("zz0000000000")
        .await
        .unwrap()
        .is_none());
    let page = lab
        .raw(
            "GET",
            "/portal/admin",
            &[("x-dev-user", DEV_DANA_UPN)],
            Body::empty(),
        )
        .await;
    assert!(page.text.contains("zz0000000000"));
    // A deployment missing from a later report is observed stopped.
    report(&lab, Target::Prod, vec![]).await;
    assert_eq!(
        lab.release(&slug, 1).await.prod.observed,
        ObservedState::Stopped
    );
    // A report for an app's release ID that does not match is unknown, not adopted.
    let mut wrong = live.clone();
    wrong.release_id = "otherid".into();
    let ack = report(&lab, Target::Prod, vec![wrong]).await;
    assert_eq!(ack.stale, 0);
    assert_eq!(lab.release(&slug, 1).await.release_id, live.release_id);
    // Without a credential nothing is accepted.
    let reply = lab
        .deployer(
            "POST",
            "/deployer/v1/prod/observed",
            "wrong-credential-value",
            Some(json!({ "deployments": [] })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let _ = app_id;
}

/// An import report for `release` with the given run, pipeline commit and checks.
fn import_report(
    release: &ReleaseView,
    repo_id: u64,
    run: (u64, u32),
    pipeline_commit: &str,
    checks: Value,
) -> Value {
    json!({
        "outcome": "imported",
        "app_id": release.app_id,
        "release_id": release.release_id,
        "image_digest": digest(release.number),
        "evidence": {
            "app_id": release.app_id,
            "release_id": release.release_id,
            "repo_id": repo_id,
            "source_commit": release.source_commit,
            "recipe_version": "1",
            "pipeline_commit": pipeline_commit,
            "run_id": run.0,
            "run_attempt": run.1,
            "image_tar_sha256": "e".repeat(64),
            "checks": checks,
        },
    })
}

#[tokio::test]
async fn an_import_needs_a_listed_build_with_every_check_passed() {
    let lab = Lab::new().await;
    let created = lab.create("Importer").await;
    let slug = created.app.slug.clone();
    let repo_id = lab.repo_id(&created.app.id).await;
    lab.save(&slug, "s1", "TITLE = 'one'\n").await;
    lab.deploy_ok(&slug, "d1").await;
    let passed = json!([{ "name": "tests", "passed": true }]);
    let post =
        |body: Value| lab.deployer("POST", "/deployer/v1/dev/built", DEV_DEPLOYER, Some(body));

    // The run is still going: the API has not listed it for import.
    let running = lab.release(&slug, 1).await;
    let run = (running.build_run_id.unwrap(), 1);
    let reply = post(import_report(
        &running,
        repo_id,
        run,
        PIPELINE_COMMIT,
        passed.clone(),
    ))
    .await;
    assert!(reply.status.is_client_error(), "{}", reply.text);
    assert!(
        reply.text.contains("not_listed_for_import"),
        "{}",
        reply.text
    );

    lab.parts
        .host
        .set_build_state(&running.release_id, BuildRunState::Succeeded);
    let listed = lab.release(&slug, 1).await;
    for (pipeline, checks, wrong) in [
        (PIPELINE_COMMIT.to_string(), json!([]), "checks_missing"),
        (
            PIPELINE_COMMIT.to_string(),
            json!([{ "name": "tests", "passed": true }, { "name": "scan", "passed": false }]),
            "checks_failed",
        ),
        ("f".repeat(40), passed.clone(), "pipeline_commit"),
    ] {
        let reply = post(import_report(&listed, repo_id, run, &pipeline, checks)).await;
        assert!(reply.status.is_client_error(), "{wrong}: {}", reply.text);
        assert!(reply.text.contains(wrong), "{wrong}: {}", reply.text);
        assert_eq!(lab.release(&slug, 1).await.build, BuildStatus::Running);
    }
    let reply = post(import_report(
        &listed,
        repo_id,
        run,
        PIPELINE_COMMIT,
        passed.clone(),
    ))
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(lab.release(&slug, 1).await.build, BuildStatus::Built);

    // A failed build is never imported afterwards.
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    let r2 = lab.deploy_ok(&slug, "d2").await;
    lab.parts
        .host
        .set_build_state(&r2.release_id, BuildRunState::Failed);
    let failed = lab.release(&slug, 2).await;
    assert_eq!(failed.build, BuildStatus::Failed);
    let run = (failed.build_run_id.unwrap(), 1);
    let reply = post(import_report(
        &failed,
        repo_id,
        run,
        PIPELINE_COMMIT,
        passed,
    ))
    .await;
    assert!(reply.status.is_client_error(), "{}", reply.text);
    assert!(reply.text.contains("build_failed"), "{}", reply.text);
    let failed = lab.release(&slug, 2).await;
    assert_eq!(failed.build, BuildStatus::Failed);
    assert!(failed.image_digest.is_none());
}

#[tokio::test]
async fn deployer_reports_count_only_for_what_the_api_requested() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Bound").await;
    let live = cluster.deployments(Target::Prod)[0].clone();
    let failed_variant = |f: &dyn Fn(&mut ObservedDeployment)| {
        let mut d = live.clone();
        d.state = ObservedState::Failed;
        f(&mut d);
        d
    };

    // Another image, another commit, a revision the API never asked for: none counts.
    for (what, entry) in [
        (
            "digest",
            failed_variant(&|d| d.image_digest = Some(digest(9))),
        ),
        (
            "commit",
            failed_variant(&|d| d.source_commit = "1".repeat(40)),
        ),
        ("revision", failed_variant(&|d| d.revision += 1)),
    ] {
        let ack = report(&lab, Target::Prod, vec![entry]).await;
        assert_eq!((ack.accepted, ack.stale), (0, 1), "{what}");
        assert_eq!(
            lab.release(&slug, 1).await.prod.observed,
            ObservedState::Serving,
            "{what}"
        );
    }
    let audit = lab.parts.store.list_audit_events(200).await.unwrap();
    assert!(audit
        .iter()
        .any(|e| e.action == "app.deployer.refused" && !e.allowed));
    // Serving needs the image that was asked for.
    let mut no_image = live.clone();
    no_image.image_digest = None;
    let ack = report(&lab, Target::Prod, vec![no_image]).await;
    assert_eq!(ack.stale, 1);
    // Revisions are stored signed: anything above i64::MAX is malformed.
    let mut huge = live.clone();
    huge.revision = u64::MAX;
    let reply = lab
        .deployer(
            "POST",
            "/deployer/v1/prod/observed",
            PROD_DEPLOYER,
            Some(json!({ "deployments": [huge] })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text);

    // Release 2 is reviewed but not published: a prod "serving" report for it is refused,
    // so it never becomes a rollback target.
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    lab.deploy_ok(&slug, "d2").await;
    let r2 = lab.build_and_serve(&mut cluster, &slug, 2).await;
    let fake = ObservedDeployment {
        app_id: app_id.clone(),
        release_number: 2,
        release_id: r2.release_id.clone(),
        source_commit: r2.source_commit.clone(),
        revision: r2.prod.revision,
        state: ObservedState::Serving,
        image_digest: r2.image_digest.clone(),
        message: None,
    };
    let ack = report(&lab, Target::Prod, vec![live.clone(), fake]).await;
    assert_eq!((ack.accepted, ack.stale), (1, 1));
    assert_ne!(
        lab.release(&slug, 2).await.prod.observed,
        ObservedState::Serving
    );
    let reply = lab
        .json(
            "POST",
            &format!("/api/v1/apps/{slug}/rollback"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": "rb2", "to": 2 })),
        )
        .await;
    assert!(reply.status.is_client_error(), "{}", reply.text);

    // A review that has ended does not open the promotion gate, even if it is reported
    // serving afterwards.
    lab.save(&slug, "s3", "TITLE = 'three'\n").await;
    lab.deploy_ok(&slug, "d3").await;
    let r3 = lab.release(&slug, 3).await;
    lab.parts
        .host
        .set_build_state(&r3.release_id, BuildRunState::Succeeded);
    let tracked = lab.release(&slug, 3).await;
    let reply = lab.built(&tracked, &digest(3)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let later =
        Utc::now() + chrono::Duration::hours(agent_devbox_protocol::limits::REVIEW_TTL_HOURS + 1);
    // Recorded with a time past the review's end, as a late report would be.
    let outcome = lab
        .parts
        .apps
        .record_observed(
            &app_id,
            3,
            Target::Dev,
            ObservedUpdate {
                revision: lab.release(&slug, 3).await.dev.revision,
                state: ObservedState::Serving,
                message: None,
                now: later,
            },
        )
        .await
        .unwrap();
    let ObservedOutcome::Recorded(recorded) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(recorded.dev.observed, ObservedState::Serving);
    assert!(recorded.dev_served_at.is_none());
    let reply = lab.promote(&slug, 3, "p3").await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text);
    assert_eq!(reply.reason().as_deref(), Some(reasons::NOT_REVIEWED));
}

#[tokio::test]
async fn an_owner_without_the_environment_can_narrow_but_not_widen_the_app() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (_, slug) = live_app(&lab, &mut cluster, "Leaver").await;
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    lab.deploy_ok(&slug, "d2").await;
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    go_live(&lab, &mut cluster, &slug, 2).await;
    lab.save(&slug, "s3", "TITLE = 'three'\n").await;
    lab.deploy_ok(&slug, "d3").await;
    lab.build_and_serve(&mut cluster, &slug, 3).await;
    add_prod_viewers(&lab, &slug, "v1", &[DEV_CAROL_UPN]).await;
    let pending = lab
        .access_ok(
            &slug,
            json!({ "request_id": "v2", "scope": { "target": "prod" }, "add": [GUS_UPN] }),
        )
        .await
        .pending
        .unwrap();
    let pending = conf_id(&pending.confirmation);

    // Bob leaves the environment's security group.
    lab.parts
        .dev_dir
        .remove_group(DEV_BOB_PRINCIPAL_ID, DEV_GROUP_FI_ID)
        .await;
    lab.cache.invalidate_principal(DEV_BOB_PRINCIPAL_ID).await;

    let refused = [
        ("deploy", lab.deploy(&slug, "d4", None).await),
        ("promote", lab.promote(&slug, 3, "p3").await),
        (
            "rollback",
            lab.json(
                "POST",
                &format!("/api/v1/apps/{slug}/rollback"),
                DEV_BOB_UPN,
                Some(json!({ "request_id": "rb1", "to": 1 })),
            )
            .await,
        ),
        (
            "grant",
            lab.access(
                &slug,
                json!({ "request_id": "v3", "scope": { "target": "prod" }, "add": [FRANK_UPN] }),
            )
            .await,
        ),
        (
            "confirm",
            lab.decide(DEV_BOB_UPN, &pending, "confirm").await,
        ),
    ];
    for (what, reply) in &refused {
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "{what}: {}",
            reply.text
        );
    }
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &pending).await.state,
        ConfirmationState::Pending
    );
    assert_eq!(lab.parts.host.dispatches().len(), 3);

    // Narrowing and reading never need it.
    let reply = lab.decide(DEV_BOB_UPN, &pending, "reject").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let removed = lab
        .access_ok(
            &slug,
            json!({ "request_id": "r1", "scope": { "target": "prod" }, "remove": [DEV_CAROL_UPN] }),
        )
        .await;
    assert_eq!(removed.removed.len(), 1);
    assert_eq!(lab.status(&slug).await.live.map(|l| l.number), Some(2));
}

#[tokio::test]
async fn revoking_by_a_shared_display_name_is_refused() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (_, slug) = live_app(&lab, &mut cluster, "Namesakes").await;
    let other_gus_id = "00000000-0000-0000-0000-000000006052";
    let other_gus_upn = "gus.two@contoso.com";
    lab.parts
        .dev_dir
        .upsert_user(person(other_gus_id, other_gus_upn, "Gus Viewer", &[]))
        .await;
    add_prod_viewers(&lab, &slug, "v1", &[GUS_UPN, other_gus_upn]).await;

    let reply = lab
        .access(
            &slug,
            json!({ "request_id": "r1", "scope": { "target": "prod" }, "remove": ["gus viewer"] }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text);
    assert_eq!(reply.reason().as_deref(), Some("ambiguous_name"));
    assert_eq!(
        reply.json()["error"]["details"]["candidates"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        lab.parts
            .apps
            .list_grants(&lab_app_id(&lab, &slug).await)
            .await
            .unwrap()
            .len(),
        2
    );
    // By UPN, then by directory ID: exactly the one named.
    let removed = lab
        .access_ok(
            &slug,
            json!({ "request_id": "r2", "scope": { "target": "prod" }, "remove": [GUS_UPN] }),
        )
        .await;
    assert_eq!(removed.removed.len(), 1);
    assert_eq!(removed.removed[0].principal_id, GUS_ID);
    // Now the name is unique again.
    let removed = lab
        .access_ok(
            &slug,
            json!({ "request_id": "r3", "scope": { "target": "prod" }, "remove": ["Gus Viewer"] }),
        )
        .await;
    assert_eq!(removed.removed.len(), 1);
    assert_eq!(removed.removed[0].principal_id, other_gus_id);
}

async fn lab_app_id(lab: &Lab, slug: &str) -> String {
    lab.status(slug).await.app.id
}

#[tokio::test]
async fn the_gateway_checks_secret_host_session_and_cookies() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (_, slug) = live_app(&lab, &mut cluster, "Gate").await;
    let (_, other) = live_app(&lab, &mut cluster, "Other Gate").await;
    let prod = prod_host(&slug);
    let other_prod = prod_host(&other);
    let nowhere = "nope.apps.example.net";

    // Missing host, missing or wrong secret.
    let no_host = lab
        .raw(
            "GET",
            "/gateway/v1/authz",
            &[("x-adb-gateway-secret", GATEWAY)],
            Body::empty(),
        )
        .await;
    assert_eq!(no_host.status, StatusCode::FORBIDDEN);
    for secret in [None, Some("not-the-gateway-secret")] {
        let mut headers = vec![
            ("x-forwarded-host", prod.as_str()),
            ("x-forwarded-method", "GET"),
        ];
        if let Some(s) = secret {
            headers.push(("x-adb-gateway-secret", s));
        }
        let reply = lab
            .raw("GET", "/gateway/v1/authz", &headers, Body::empty())
            .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert!(!reply.text.contains("secret"), "{}", reply.text);
    }

    // No session: GET starts sign-in on the app origin itself, anything else is 401. An
    // unknown host gets the same answer, so nobody learns which hosts are apps.
    for host in [prod.as_str(), nowhere] {
        let reply = lab.authz(host, None, "GET").await;
        assert_eq!(reply.status, StatusCode::FOUND);
        assert_eq!(
            reply.header("location"),
            Some(format!("https://{host}/_adb/login?rd=%2Fdashboard"))
        );
    }
    assert_eq!(
        lab.authz(&prod, None, "POST").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        lab.authz(&prod, Some("garbage"), "GET").await.status,
        StatusCode::FOUND
    );

    // /_adb/login answers only on app-shaped hosts.
    let reply = lab
        .raw(
            "GET",
            "/_adb/login?rd=%2F",
            &[("x-forwarded-host", "portal.contoso.com")],
            Body::empty(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(reply.cookie(PRELOGIN).is_none());

    // The management hop needs the normal sign-in, and a state made by /_adb/login for
    // exactly this host.
    let (nonce, login_path) = lab.app_login(&prod, "/x").await;
    let reply = lab.raw("GET", &login_path, &[], Body::empty()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let login_url = url::Url::parse(&format!("{PORTAL}{login_path}")).unwrap();
    let param = |name: &str| {
        login_url
            .query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.to_string())
            .unwrap()
    };
    let state = param("state");
    assert!(
        !state.contains(&nonce),
        "the nonce itself never leaves the app origin"
    );
    let (nh, rest) = state.split_once('.').unwrap();
    let tampered = format!("{}.{rest}", "a".repeat(nh.len()));
    for bad in [
        format!("/gateway/v1/login?host={}&rd=%2Fx", enc(&prod)),
        format!(
            "/gateway/v1/login?host={}&rd=%2Fx&state={}",
            enc(&prod),
            enc(&tampered)
        ),
        format!(
            "/gateway/v1/login?host={}&rd=%2Fx&state={}",
            enc(&other_prod),
            enc(&state)
        ),
        format!(
            "/gateway/v1/login?host=portal.contoso.com&rd=%2Fx&state={}",
            enc(&state)
        ),
    ] {
        let reply = lab.portal_login(DEV_BOB_UPN, &bad).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
        assert!(reply.header("location").is_none());
    }

    // The code is single use, bound to its host and to the browser that started sign-in.
    let login = lab.portal_login(DEV_BOB_UPN, &login_path).await;
    assert_eq!(login.status, StatusCode::FOUND, "{}", login.text);
    let location = url::Url::parse(&login.header("location").unwrap()).unwrap();
    let callback = format!("{}?{}", location.path(), location.query().unwrap());
    let wrong_host = lab.callback(&other_prod, &callback, Some(&nonce)).await;
    assert_eq!(wrong_host.status, StatusCode::UNAUTHORIZED);
    assert!(session_from(&wrong_host).is_none());
    let (other_nonce, _) = lab.app_login(&prod, "/x").await;
    for cookie in [None, Some(other_nonce.as_str())] {
        let reply = lab.callback(&prod, &callback, cookie).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{cookie:?}");
        assert!(session_from(&reply).is_none());
    }
    let first = lab.callback(&prod, &callback, Some(&nonce)).await;
    assert_eq!(first.status, StatusCode::FOUND, "{}", first.text);
    assert_eq!(first.header("location").as_deref(), Some("/x"));
    let set = first
        .headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect::<Vec<_>>();
    let session_cookie = set
        .iter()
        .find(|c| c.starts_with("__Host-adb-session="))
        .unwrap();
    for attr in ["Path=/", "Secure", "HttpOnly", "SameSite=Lax"] {
        assert!(session_cookie.contains(attr), "{session_cookie}");
    }
    assert!(!session_cookie.contains("Domain"));
    assert_eq!(first.cookie(PRELOGIN).as_deref(), Some(""));
    let replay = lab.callback(&prod, &callback, Some(&nonce)).await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED);
    let session = session_from(&first).unwrap();

    // Only a path on this host is kept.
    for (rd, want) in [
        ("/a?b=1".to_string(), "/a?b=1"),
        (format!("https://{other_prod}/a"), "/"),
        ("//evil.example.org/".to_string(), "/"),
    ] {
        let (nonce, path) = lab.app_login(&prod, &rd).await;
        let login = lab.portal_login(DEV_BOB_UPN, &path).await;
        let location = url::Url::parse(&login.header("location").unwrap()).unwrap();
        let callback = format!("{}?{}", location.path(), location.query().unwrap());
        // The callback falls back to Host when there is no X-Forwarded-Host.
        let reply = lab
            .raw(
                "GET",
                &callback,
                &[("host", &prod), ("cookie", &format!("{PRELOGIN}={nonce}"))],
                Body::empty(),
            )
            .await;
        assert_eq!(reply.status, StatusCode::FOUND, "{rd}: {}", reply.text);
        assert_eq!(reply.header("location").as_deref(), Some(want), "{rd}");
    }

    // Allowed: the user header is set by the API and the app gets no cookie at all.
    let mut headers = vec![
        ("x-adb-gateway-secret", GATEWAY),
        ("x-forwarded-host", prod.as_str()),
        ("x-forwarded-uri", "/"),
        ("x-forwarded-method", "GET"),
        ("x-adb-user", "mallory@contoso.com"),
    ];
    let cookie = format!("theme=dark; __Host-adb-session={session}; lang=en");
    headers.push(("cookie", &cookie));
    let reply = lab
        .raw("GET", "/gateway/v1/authz", &headers, Body::empty())
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("x-adb-user").as_deref(), Some(DEV_BOB_UPN));
    assert_eq!(reply.header("cookie").as_deref(), Some(""));
    // A service worker script is refused even for the owner.
    headers.push(("service-worker", "script"));
    let reply = lab
        .raw("GET", "/gateway/v1/authz", &headers, Body::empty())
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    // A session for one host is refused on another, even for the same owner.
    assert_eq!(
        lab.authz(&other_prod, Some(&session), "GET").await.status,
        StatusCode::FOUND
    );

    // One refusal for no access, a host that is no app, and a paused app; it names nobody.
    let carol = lab.gateway_session(DEV_CAROL_UPN, &prod).await;
    let no_access = lab.authz(&prod, Some(&carol), "GET").await;
    let ghost = lab.gateway_session(DEV_BOB_UPN, nowhere).await;
    let unknown = lab.authz(nowhere, Some(&ghost), "GET").await;
    let other_session = lab.gateway_session(DEV_BOB_UPN, &other_prod).await;
    let _: AdminAppRow = lab
        .ok(
            "POST",
            &format!("/api/v1/admin/apps/{other}/pause"),
            DEV_DANA_UPN,
            Some(json!({ "reason": "data review" })),
        )
        .await;
    let paused = lab.authz(&other_prod, Some(&other_session), "GET").await;
    for reply in [&no_access, &unknown, &paused] {
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert_eq!(reply.text, no_access.text);
        assert_eq!(
            reply.header("content-type"),
            no_access.header("content-type")
        );
        assert!(!reply.text.contains(DEV_BOB_UPN), "{}", reply.text);
        assert!(!reply.text.contains("paused"), "{}", reply.text);
    }

    // ingress-nginx copies Set-Cookie from an authorization answer onto the app's
    // response: authz never sends one, whatever it answers.
    let answers = [
        (
            lab.authz(&prod, Some(&session), "GET").await,
            StatusCode::OK,
        ),
        (lab.authz(&prod, None, "GET").await, StatusCode::FOUND),
        (
            lab.authz(&prod, None, "POST").await,
            StatusCode::UNAUTHORIZED,
        ),
        (
            lab.authz(&prod, Some(&carol), "GET").await,
            StatusCode::FORBIDDEN,
        ),
    ];
    for (reply, status) in &answers {
        assert_eq!(reply.status, *status);
        assert!(reply.header("set-cookie").is_none(), "{status}");
    }

    // Logout clears the cookie.
    let out = lab
        .raw(
            "GET",
            "/_adb/logout",
            &[("x-forwarded-host", &prod)],
            Body::empty(),
        )
        .await;
    assert!(out.header("set-cookie").unwrap().contains("Max-Age=0"));

    // No secret configured: refused, unless dev auth.
    let strict = Lab::with(|s| s.gateway_secret = None).await;
    let mut state = strict.state.clone();
    state.dev_auth = false;
    let router = api_router(state);
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/gateway/v1/authz")
                .header("x-forwarded-host", "x.apps.example.net")
                .header("x-adb-gateway-secret", GATEWAY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_restore_drill_rediscovers_what_runs_and_suspends_every_grant() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Drill").await;
    let prod = prod_host(&slug);
    let repo_id = lab
        .parts
        .apps
        .get_app(&app_id)
        .await
        .unwrap()
        .unwrap()
        .repo_id;
    add_prod_viewers(&lab, &slug, "v1", &[GUS_UPN, DEV_CAROL_UPN]).await;
    // A confirmation still outstanding at backup time.
    let outstanding = lab
        .access_ok(
            &slug,
            json!({ "request_id": "v2", "scope": { "target": "prod" }, "add": [FRANK_UPN] }),
        )
        .await
        .pending
        .unwrap();
    let outstanding = conf_id(&outstanding.confirmation);
    let gus = lab.gateway_session(GUS_UPN, &prod).await;
    let carol = lab.gateway_session(DEV_CAROL_UPN, &prod).await;
    let (quiet_id, quiet) = live_app(&lab, &mut cluster, "Quiet").await;
    let quiet_prod = prod_host(&quiet);
    let quiet_owner = lab.gateway_session(DEV_BOB_UPN, &quiet_prod).await;

    // The backup.
    let backup = lab.parts.db.copy().await;

    // After the backup: release 2 goes live, Carol is removed, a new app is made.
    let s2 = lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    lab.deploy_ok(&slug, "d2").await;
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    let live2 = go_live(&lab, &mut cluster, &slug, 2).await;
    lab.access_ok(
        &slug,
        json!({ "request_id": "r1", "scope": { "target": "prod" }, "remove": [DEV_CAROL_UPN] }),
    )
    .await;
    assert_eq!(
        lab.authz(&prod, Some(&carol), "GET").await.status,
        StatusCode::FORBIDDEN
    );
    let newer = lab.create("After Backup").await;
    let s3 = lab.save(&slug, "s3", "TITLE = 'three'\n").await;
    // An administrator pauses Quiet; production stops it.
    let _: AdminAppRow = lab
        .ok(
            "POST",
            &format!("/api/v1/admin/apps/{quiet}/pause"),
            DEV_DANA_UPN,
            Some(json!({ "reason": "data review" })),
        )
        .await;
    cluster.converge(&lab, Target::Prod).await;
    let quiet_stamp = cluster.stamped(Target::Prod, &quiet_id);
    assert!(cluster
        .deployments(Target::Prod)
        .iter()
        .any(|d| d.app_id == quiet_id && d.state == ObservedState::Stopped));

    // Restore the database, as restore.sh does: the dump, then the restore marker. The
    // source host and the cluster carry on. This server lacks the template of the app made
    // after the backup.
    backup
        .apps
        .set_control_flag(RESTORE_PENDING, Utc::now())
        .await
        .unwrap();
    let restored = Lab::over(
        Parts {
            store: backup.store.clone(),
            apps: backup.apps.clone(),
            db: backup,
            templates: Arc::new(TemplateSet::empty("no templates on the restored server")),
            ..lab.parts.clone()
        },
        lab.state.app_settings.clone(),
    );

    // The restored database would send production back: the deployer refuses it.
    let desired = restored.desired(Target::Prod).await;
    let stale = desired
        .deployments
        .iter()
        .find(|d| d.app_id == app_id)
        .unwrap();
    assert_eq!(stale.release_number, 1);
    assert!(stale.revision < cluster.stamped(Target::Prod, &app_id));
    assert!(stale.revision < live2.prod.revision);
    cluster.converge(&restored, Target::Prod).await;
    assert_eq!(
        cluster
            .deployments(Target::Prod)
            .iter()
            .find(|d| d.app_id == app_id)
            .unwrap()
            .release_number,
        2
    );
    // Until reconcile only owners get in: the restored grant does not let Carol back in,
    // and no access can be added or confirmed.
    assert_eq!(
        restored.authz(&prod, Some(&carol), "GET").await.status,
        StatusCode::FORBIDDEN
    );
    let owner = restored.gateway_session(DEV_BOB_UPN, &prod).await;
    assert_eq!(
        restored.authz(&prod, Some(&owner), "GET").await.status,
        StatusCode::OK
    );
    let reply = restored
        .access(
            &slug,
            json!({ "request_id": "v9", "scope": { "target": "prod" }, "add": [ERIN_UPN] }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text);
    assert_eq!(reply.reason().as_deref(), Some("restore_pending"));
    let reply = restored.decide(DEV_BOB_UPN, &outstanding, "confirm").await;
    assert!(reply.status.is_client_error(), "{}", reply.text);
    assert_eq!(
        restored.confirmation(DEV_BOB_UPN, &outstanding).await.state,
        ConfirmationState::Pending
    );
    let list: Value = restored
        .ok("GET", "/api/v1/admin/apps", DEV_DANA_UPN, None)
        .await;
    assert!(list["restore_pending_since"].is_string(), "{list}");
    let page = restored
        .raw(
            "GET",
            "/portal/admin",
            &[("x-dev-user", DEV_DANA_UPN)],
            Body::empty(),
        )
        .await;
    assert!(page.text.contains("restore-pending"), "{}", page.text);

    let reply = restored
        .json(
            "POST",
            "/api/v1/admin/reconcile?after_restore=true",
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    // What runs is known only from reports newer than the restore.
    let reply = restored
        .json("POST", "/api/v1/admin/reconcile", DEV_DANA_UPN, None)
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text);
    assert_eq!(reply.reason().as_deref(), Some("deployer_not_reported"));
    cluster.converge(&restored, Target::Dev).await;
    // The marker makes any reconcile an after-restore one, and is cleared by it.
    let report: ReconcileReport = restored
        .ok("POST", "/api/v1/admin/reconcile", DEV_DANA_UPN, None)
        .await;
    let list: Value = restored
        .ok("GET", "/api/v1/admin/apps", DEV_DANA_UPN, None)
        .await;
    assert!(list.get("restore_pending_since").is_none(), "{list}");
    assert_eq!(
        report.apps_rediscovered,
        vec![newer.app.slug.clone()],
        "{report:?}"
    );
    assert!(report.drafts_advanced.contains(&slug), "{report:?}");
    assert!(
        report
            .releases_rediscovered
            .iter()
            .any(|r| r.contains(&slug) && r.contains("release 2")),
        "{report:?}"
    );
    assert_eq!(report.grants_unproven.len(), 2, "{report:?}");
    assert!(report.confirmations_invalidated >= 1);

    // What runs and what was saved are back; no authority is.
    let status = restored.status(&slug).await;
    assert_eq!(status.live.as_ref().map(|l| l.number), Some(2));
    assert_eq!(status.draft.commit, s3);
    let r2 = restored.release(&slug, 2).await;
    assert_eq!(r2.source_commit, s2);
    assert_eq!(r2.image_digest.as_deref(), Some(digest(2).as_str()));
    let desired = restored.desired(Target::Prod).await;
    let serve = desired
        .deployments
        .iter()
        .find(|d| d.app_id == app_id && d.state == DesiredState::Serve)
        .unwrap();
    assert_eq!(serve.release_number, 2);
    assert!(serve.revision >= cluster.stamped(Target::Prod, &app_id));
    cluster.converge(&restored, Target::Prod).await;
    assert_eq!(
        restored.authz(&prod, Some(&carol), "GET").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        restored.authz(&prod, Some(&gus), "GET").await.status,
        StatusCode::FORBIDDEN
    );
    let owner = restored.gateway_session(DEV_BOB_UPN, &prod).await;
    assert_eq!(
        restored.authz(&prod, Some(&owner), "GET").await.status,
        StatusCode::OK
    );
    assert_eq!(
        restored.confirmation(DEV_BOB_UPN, &outstanding).await.state,
        ConfirmationState::Superseded
    );
    let check: AccessCheckResponse = restored
        .ok(
            "GET",
            &format!(
                "/api/v1/apps/{slug}/access/check?principal={}&target=prod",
                enc(GUS_UPN)
            ),
            DEV_BOB_UPN,
            None,
        )
        .await;
    assert!(!check.allowed);
    assert!(
        check.via.iter().any(|v| v.contains("suspended")),
        "{check:?}"
    );
    // Re-adding needs both confirmations again.
    add_prod_viewers(&restored, &slug, "v3", &[GUS_UPN]).await;
    assert_eq!(
        restored.authz(&prod, Some(&gus), "GET").await.status,
        StatusCode::OK
    );
    // The rediscovered app is Bob's and has no viewers; without its template it stays
    // paused.
    let rediscovered = restored.status(&newer.app.slug).await;
    assert_eq!(rediscovered.app.owner_upn, DEV_BOB_UPN);
    assert_eq!(rediscovered.draft.commit, newer.draft_commit);
    let stored = restored
        .parts
        .apps
        .get_app(&newer.app.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, agent_devbox_protocol::AppState::Paused);
    assert!(
        stored
            .pause_reason
            .as_deref()
            .unwrap_or("")
            .contains("template"),
        "{:?}",
        stored.pause_reason
    );
    // The pause made after the backup survives: Quiet is paused again, at a revision the
    // deployer accepts, and stays stopped.
    let quiet_app = restored
        .parts
        .apps
        .get_app(&quiet_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(quiet_app.state, agent_devbox_protocol::AppState::Paused);
    assert!(quiet_app.prod_revision >= quiet_stamp);
    assert!(
        report.notes.iter().any(|n| n.contains(&quiet)),
        "{report:?}"
    );
    let desired = restored.desired(Target::Prod).await;
    let entry = desired
        .deployments
        .iter()
        .find(|d| d.app_id == quiet_id)
        .unwrap();
    assert_eq!(entry.state, DesiredState::Paused);
    assert!(entry.revision >= quiet_stamp);
    cluster.converge(&restored, Target::Prod).await;
    assert!(cluster
        .deployments(Target::Prod)
        .iter()
        .any(|d| d.app_id == quiet_id && d.state == ObservedState::Stopped));
    assert_eq!(
        restored
            .authz(&quiet_prod, Some(&quiet_owner), "GET")
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    // main stayed where release 2 put it.
    assert_eq!(
        lab.parts
            .host
            .read_ref(repo_id, RELEASED_BRANCH)
            .await
            .unwrap(),
        Some(s2)
    );
    // Running it again finds nothing new.
    let again: ReconcileReport = restored
        .ok("POST", "/api/v1/admin/reconcile", DEV_DANA_UPN, None)
        .await;
    assert!(
        again.apps_rediscovered.is_empty()
            && again.drafts_advanced.is_empty()
            && again.releases_rediscovered.is_empty(),
        "{again:?}"
    );
}

#[tokio::test]
async fn a_restore_adopts_the_orders_given_after_the_backup() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    // In the backup: one app live at release 1, and one repository that breaks later.
    let (moved_id, moved) = live_app(&lab, &mut cluster, "Moved On").await;
    let broken = lab.create("Broken Repo").await;
    let backup = lab.parts.db.copy().await;

    // After it: release 2 goes live and the app is paused, so production last reported a
    // stopped release the backup never saw; a review runs; a new app is live.
    lab.save(&moved, "s2", "TITLE = 'two'\n").await;
    lab.deploy_ok(&moved, "d2").await;
    lab.build_and_serve(&mut cluster, &moved, 2).await;
    go_live(&lab, &mut cluster, &moved, 2).await;
    let _: AdminAppRow = lab
        .ok(
            "POST",
            &format!("/api/v1/admin/apps/{moved}/pause"),
            DEV_DANA_UPN,
            Some(json!({ "reason": "data review" })),
        )
        .await;
    cluster.converge(&lab, Target::Prod).await;
    let (fresh_id, fresh) = live_app(&lab, &mut cluster, "Fresh").await;
    cluster.converge(&lab, Target::Dev).await;
    lab.parts
        .host
        .delete_repo(lab.repo_id(&broken.app.id).await);

    backup
        .apps
        .set_control_flag(RESTORE_PENDING, Utc::now())
        .await
        .unwrap();
    let restored = Lab::over(
        Parts {
            store: backup.store.clone(),
            apps: backup.apps.clone(),
            db: backup,
            ..lab.parts.clone()
        },
        lab.state.app_settings.clone(),
    );
    cluster.converge(&restored, Target::Dev).await;
    cluster.converge(&restored, Target::Prod).await;
    let report: ReconcileReport = restored
        .ok("POST", "/api/v1/admin/reconcile", DEV_DANA_UPN, None)
        .await;

    // The repository that is gone is a note, not the end of the pass.
    assert!(
        report.notes.iter().any(|n| n.contains(&broken.app.slug)),
        "{report:?}"
    );
    let app = |id: String| {
        let apps = restored.parts.apps.clone();
        async move { apps.get_app(&id).await.unwrap().unwrap() }
    };
    // The pause survives, on the release production was last told to run.
    let moved_app = app(moved_id.clone()).await;
    assert_eq!(moved_app.state, agent_devbox_protocol::AppState::Paused);
    let desired = restored.desired(Target::Prod).await;
    let entry = desired
        .deployments
        .iter()
        .find(|d| d.app_id == moved_id && d.state == DesiredState::Paused)
        .unwrap();
    assert_eq!(entry.release_number, 2);
    // Every later request is above every stamp, on both targets.
    for target in [Target::Dev, Target::Prod] {
        let stamped = cluster.stamped(target, &moved_id);
        let revision = match target {
            Target::Dev => moved_app.dev_revision,
            Target::Prod => moved_app.prod_revision,
        };
        assert!(revision >= stamped, "{target:?}: {revision} < {stamped}");
    }
    // The new app is back where it belongs, live and not paused.
    let fresh_app = app(fresh_id.clone()).await;
    assert_eq!(
        (fresh_app.env_id.as_str(), fresh_app.sbu.as_str()),
        (ENV, "fi")
    );
    assert_eq!(fresh_app.state, agent_devbox_protocol::AppState::Active);
    assert_eq!(fresh_app.owner_id, DEV_BOB_PRINCIPAL_ID);
    assert_eq!(
        restored.status(&fresh).await.live.map(|l| l.number),
        Some(1)
    );
    cluster.converge(&restored, Target::Prod).await;
    assert!(cluster
        .deployments(Target::Prod)
        .iter()
        .any(|d| d.app_id == fresh_id && d.state == ObservedState::Serving));
}

#[tokio::test]
async fn a_release_number_used_twice_is_not_adopted() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Twice").await;
    let one = cluster.deployments(Target::Prod);
    let backup = lab.parts.db.copy().await;
    let release_two = async |lab: &Lab, title: &str| {
        lab.save(&slug, title, &format!("TITLE = '{title}'\n"))
            .await;
        lab.deploy_ok(&slug, title).await;
    };
    release_two(&lab, "ours").await;
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    go_live(&lab, &mut cluster, &slug, 2).await;

    // The restored database gave the number 2 to another release before it was reconciled.
    let restored = Lab::over(
        Parts {
            store: backup.store.clone(),
            apps: backup.apps.clone(),
            db: backup,
            ..lab.parts.clone()
        },
        lab.state.app_settings.clone(),
    );
    let head = lab.parts.apps.get_app(&app_id).await.unwrap().unwrap();
    let old = restored.parts.apps.get_app(&app_id).await.unwrap().unwrap();
    restored
        .parts
        .apps
        .advance_draft(&app_id, &old.draft.commit, head.draft, None)
        .await
        .unwrap();
    restored.deploy_ok(&slug, "theirs").await;
    // Production is in the middle of the switch: release 1 has not been removed yet.
    let both = [one, cluster.deployments(Target::Prod)].concat();
    report(&restored, Target::Dev, cluster.deployments(Target::Dev)).await;
    report(&restored, Target::Prod, both).await;
    let result: ReconcileReport = restored
        .ok("POST", "/api/v1/admin/reconcile", DEV_DANA_UPN, None)
        .await;
    assert!(
        result
            .notes
            .iter()
            .any(|n| n.contains("release 2 on prod has a different release ID")),
        "{result:?}"
    );
    // Release 1 stays the one to serve, by an order the deployer will obey.
    let desired = restored.desired(Target::Prod).await;
    let serving: Vec<_> = desired
        .deployments
        .iter()
        .filter(|d| d.app_id == app_id && d.state == DesiredState::Serve)
        .map(|d| {
            (
                d.release_number,
                d.revision > cluster.stamped(Target::Prod, &app_id),
            )
        })
        .collect();
    assert_eq!(serving, [(1, true)]);
}

#[tokio::test]
async fn portal_pages_escape_names_and_send_security_headers() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let name = "<script>alert(1)</script> & 'Co'";
    let created = lab.create(name).await;
    let slug = created.app.slug.clone();
    lab.save(&slug, "s1", "TITLE = 'one'\n").await;
    lab.deploy_ok(&slug, "d1").await;
    lab.build_and_serve(&mut cluster, &slug, 1).await;
    let pending: ConfirmationRequired = data(lab.promote(&slug, 1, "p1").await.json());
    let id = conf_id(&pending.confirmation);
    let (page, _) = lab.confirm_page(DEV_BOB_UPN, &id).await;
    let admin = lab
        .raw(
            "GET",
            "/portal/admin",
            &[("x-dev-user", DEV_DANA_UPN)],
            Body::empty(),
        )
        .await;
    let missing = lab
        .raw(
            "GET",
            "/portal/confirm/cfnothing",
            &[("x-dev-user", DEV_BOB_UPN)],
            Body::empty(),
        )
        .await;
    let anonymous = lab
        .raw("GET", &format!("/portal/confirm/{id}"), &[], Body::empty())
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    for reply in [&page, &admin] {
        assert_eq!(reply.status, StatusCode::OK);
        assert!(!reply.text.contains("<script"), "{}", reply.text);
        assert!(
            reply
                .text
                .contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; "),
            "{}",
            reply.text
        );
    }
    for reply in [&page, &admin, &missing, &anonymous] {
        assert_eq!(
            reply.header("content-security-policy").as_deref(),
            Some("default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")
        );
        assert_eq!(reply.header("x-frame-options").as_deref(), Some("DENY"));
        assert_eq!(
            reply.header("x-content-type-options").as_deref(),
            Some("nosniff")
        );
        assert_eq!(
            reply.header("referrer-policy").as_deref(),
            Some("same-origin")
        );
        assert_eq!(reply.header("cache-control").as_deref(), Some("no-store"));
    }
}

#[tokio::test]
async fn the_portal_takes_only_browser_navigations_from_its_own_origin() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let created = lab.create("Navigator").await;
    let slug = created.app.slug.clone();
    lab.save(&slug, "s1", "TITLE = 'one'\n").await;
    lab.deploy_ok(&slug, "d1").await;
    lab.build_and_serve(&mut cluster, &slug, 1).await;
    let promote: ConfirmationRequired = data(lab.promote(&slug, 1, "p1").await.json());
    let a = conf_id(&promote.confirmation);
    let grant = lab
        .access_ok(
            &slug,
            json!({ "request_id": "g1", "scope": { "target": "review", "release": 1 }, "add": [GUS_UPN] }),
        )
        .await;
    let b = conf_id(&grant.pending.unwrap().confirmation);

    // Both pages open at once: each has its own cookie.
    let (page_a, token_a) = lab.confirm_page(DEV_BOB_UPN, &a).await;
    let (_, token_b) = lab.confirm_page(DEV_BOB_UPN, &b).await;
    assert_eq!(page_a.status, StatusCode::OK);
    let (token_a, token_b) = (token_a.unwrap(), token_b.unwrap());
    let jar = format!("{}={token_a}; {}={token_b}", csrf_name(&a), csrf_name(&b));
    let form = format!("decision=confirm&csrf={token_a}");
    let full: Vec<(&str, &str)> = vec![
        ("origin", PORTAL),
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-user", "?1"),
        ("sec-fetch-dest", "document"),
    ];
    let post = |headers: Vec<(&'static str, String)>| {
        let lab = &lab;
        let a = a.clone();
        let form = form.clone();
        async move {
            let refs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            lab.raw(
                "POST",
                &format!("/portal/confirm/{a}"),
                &refs,
                Body::from(form),
            )
            .await
        }
    };
    let base = |skip: &str, replace: Option<(&'static str, &str)>| {
        let mut h: Vec<(&'static str, String)> = vec![
            ("x-dev-user", DEV_BOB_UPN.to_string()),
            (
                "content-type",
                "application/x-www-form-urlencoded".to_string(),
            ),
            ("cookie", jar.clone()),
        ];
        for (k, v) in &full {
            let k: &'static str = match *k {
                "origin" => "origin",
                "sec-fetch-site" => "sec-fetch-site",
                "sec-fetch-mode" => "sec-fetch-mode",
                "sec-fetch-user" => "sec-fetch-user",
                _ => "sec-fetch-dest",
            };
            if k == skip {
                continue;
            }
            match replace {
                Some((rk, rv)) if rk == k => h.push((k, rv.to_string())),
                _ => h.push((k, (*v).to_string())),
            }
        }
        h
    };
    // Each navigation header must be present and right; `Origin: null` is refused.
    for skip in [
        "sec-fetch-site",
        "sec-fetch-mode",
        "sec-fetch-user",
        "sec-fetch-dest",
        "origin",
    ] {
        assert_eq!(
            post(base(skip, None)).await.status,
            StatusCode::FORBIDDEN,
            "without {skip}"
        );
    }
    for (k, v) in [
        ("origin", "null"),
        ("sec-fetch-mode", "cors"),
        ("sec-fetch-mode", "no-cors"),
        ("sec-fetch-dest", "empty"),
        ("sec-fetch-dest", "iframe"),
        ("sec-fetch-user", "?0"),
    ] {
        assert_eq!(
            post(base("", Some((k, v)))).await.status,
            StatusCode::FORBIDDEN,
            "{k}: {v}"
        );
    }
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &a).await.state,
        ConfirmationState::Pending
    );

    // The real thing: a form post from the portal's own page, with the other page's cookie
    // still in the jar.
    let ok = post(base("", None)).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text);
    assert_eq!(
        lab.confirmation(DEV_BOB_UPN, &a).await.state,
        ConfirmationState::Confirmed
    );
    let form_b = format!("decision=confirm&csrf={token_b}");
    let mut hb: Vec<(&str, &str)> = vec![
        ("x-dev-user", DEV_BOB_UPN),
        ("content-type", "application/x-www-form-urlencoded"),
        ("cookie", &jar),
    ];
    hb.extend(full.iter().copied());
    let ok_b = lab
        .raw(
            "POST",
            &format!("/portal/confirm/{b}"),
            &hb,
            Body::from(form_b),
        )
        .await;
    assert_eq!(ok_b.status, StatusCode::OK, "{}", ok_b.text);
}

#[tokio::test]
async fn rollback_goes_only_to_a_release_that_served_production() {
    let lab = Lab::new().await;
    let mut cluster = Cluster::default();
    let (app_id, slug) = live_app(&lab, &mut cluster, "Backstop").await;
    let repo_id = lab.repo_id(&app_id).await;
    let s1 = lab.release(&slug, 1).await.source_commit;

    // Release 2 is built but nobody reviewed it and it never served production.
    lab.save(&slug, "s2", "TITLE = 'two'\n").await;
    let r2 = lab.deploy_ok(&slug, "d2").await;
    lab.parts
        .host
        .set_build_state(&r2.release_id, BuildRunState::Succeeded);
    let tracked = lab.release(&slug, 2).await;
    let reply = lab.built(&tracked, &digest(2)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(lab.release(&slug, 2).await.build, BuildStatus::Built);
    for to in [2, 1, 7] {
        let reply = lab
            .json(
                "POST",
                &format!("/api/v1/apps/{slug}/rollback"),
                DEV_BOB_UPN,
                Some(json!({ "request_id": format!("rb-{to}"), "to": to })),
            )
            .await;
        assert!(reply.status.is_client_error(), "to {to}: {}", reply.text);
    }
    assert!(lab
        .parts
        .apps
        .list_confirmations(&app_id, true)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        lab.parts
            .host
            .read_ref(repo_id, RELEASED_BRANCH)
            .await
            .unwrap(),
        Some(s1.clone())
    );

    // A proper rollback (2 live, back to 1) never calls `advance_ref` for `main`.
    lab.build_and_serve(&mut cluster, &slug, 2).await;
    go_live(&lab, &mut cluster, &slug, 2).await;
    let advances = lab.parts.host.call_counts().1;
    let reply = lab
        .json(
            "POST",
            &format!("/api/v1/apps/{slug}/rollback"),
            DEV_BOB_UPN,
            Some(json!({ "request_id": "rb-ok", "to": 1 })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let pending: ConfirmationRequired = data(reply.json());
    lab.confirm(DEV_BOB_UPN, &conf_id(&pending.confirmation))
        .await;
    cluster.converge(&lab, Target::Prod).await;
    assert_eq!(lab.status(&slug).await.live.map(|l| l.number), Some(1));
    // The draft checkpoint moves `draft`, never `main`.
    let main_advances = lab.parts.host.call_counts().1 - advances;
    assert!(main_advances <= 1, "{main_advances}");
    let r1 = lab
        .parts
        .apps
        .get_release(&app_id, 1)
        .await
        .unwrap()
        .unwrap();
    assert!(r1.prod_rollback);
}

#[tokio::test]
async fn a_preview_runs_the_pushed_commit_and_opens_only_for_its_owner() {
    let lab = Lab::new().await;
    let app = lab.create("Peek").await;
    let uri = "/api/v1/apps/peek/preview";
    let start = |commit: String| {
        let lab = &lab;
        async move {
            let body = Some(json!({ "commit": commit }));
            let reply = lab.json("POST", uri, DEV_BOB_UPN, body).await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
            data::<PreviewView>(reply.json())
        }
    };
    let none = lab.json("GET", uri, DEV_BOB_UPN, None).await;
    assert_eq!(none.status, StatusCode::NOT_FOUND);
    assert!(lab.status("peek").await.preview.is_none());

    let first = start(app.draft_commit.clone()).await;
    let host = format!("peek-preview.{DEV_DOMAIN}");
    assert_eq!(first.url, format!("https://{host}/"));
    assert_eq!(first.state, PreviewState::Waiting);
    // Only the owner asks for it or sees it, and only a commit of this app is run.
    let carol = lab.json("POST", uri, DEV_CAROL_UPN, Some(json!({}))).await;
    assert_eq!(carol.status, StatusCode::NOT_FOUND);
    let other = Some(json!({ "commit": "a".repeat(40) }));
    let other = lab.json("POST", uri, DEV_BOB_UPN, other).await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.text);

    // The dev deployer learns what to run and gets the files; the prod one gets neither.
    let list = "/deployer/v1/dev/previews";
    let wrong = lab.deployer("GET", list, PROD_DEPLOYER, None).await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    let desired: DesiredPreviews = data(lab.deployer("GET", list, DEV_DEPLOYER, None).await.json());
    let [want] = desired.previews.as_slice() else {
        panic!("{desired:?}")
    };
    assert_eq!(
        (want.host.as_str(), &want.commit),
        (host.as_str(), &app.draft_commit)
    );
    assert!(want.needs_report);
    let files_uri = format!("/deployer/v1/dev/previews/{}/source", app.app.id);
    let files: SourceSnapshot = data(
        lab.deployer("GET", &files_uri, DEV_DEPLOYER, None)
            .await
            .json(),
    );
    assert_eq!(files.commit, app.draft_commit);
    assert!(files.files.iter().any(|f| f.path == "deps.lock"));

    // A waiting owner hears of the report at once.
    let png = b"\x89PNG\r\n\x1a\nrest";
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    let report_uri = format!("/deployer/v1/dev/previews/{}", app.app.id);
    let report = |commit: &str| {
        json!({
            "commit": commit,
            "state": "ready",
            "checks": [{ "name": "types", "state": "failed", "detail": "x".repeat(5000) }],
            "finished": true,
            "screenshot_b64": encoded,
        })
    };
    let waiting = format!("{uri}?commit={}&wait=20", app.draft_commit);
    let (seen, reported) = tokio::join!(
        lab.json("GET", &waiting, DEV_BOB_UPN, None),
        lab.deployer(
            "POST",
            &report_uri,
            DEV_DEPLOYER,
            Some(report(&app.draft_commit))
        ),
    );
    assert_eq!(
        reported.json()["data"]["recorded"],
        true,
        "{}",
        reported.text
    );
    let seen: PreviewView = data(seen.json());
    assert!(seen.finished && seen.has_screenshot);
    assert!(seen.checks[0].detail.len() < 2100);
    let shot = lab
        .json("GET", &format!("{uri}/screenshot"), DEV_BOB_UPN, None)
        .await;
    assert_eq!(shot.json()["data"]["png_b64"], encoded);
    assert_eq!(lab.status("peek").await.preview.unwrap().checks.len(), 1);

    // A new push starts over. A late report on the old commit changes nothing.
    let next = lab.save("peek", "s1", "TITLE = 'two'\n").await;
    let again = start(next.clone()).await;
    assert!(!again.finished && !again.has_screenshot);
    let late = lab
        .deployer(
            "POST",
            &report_uri,
            DEV_DEPLOYER,
            Some(report(&app.draft_commit)),
        )
        .await;
    assert_eq!(late.json()["data"]["recorded"], false);
    // Nor does another computer with the older version take the preview back.
    let old = Some(json!({ "commit": app.draft_commit }));
    let old = lab.json("POST", uri, DEV_BOB_UPN, old).await;
    assert_eq!(old.status, StatusCode::CONFLICT, "{}", old.text);
    let changed: DesiredPreviews = data(
        lab.deployer(
            "GET",
            &format!("{list}?since={}&wait=20", desired.cursor),
            DEV_DEPLOYER,
            None,
        )
        .await
        .json(),
    );
    assert_eq!(changed.previews[0].commit, next);

    // The address opens for the owner, and for nobody else however much they were granted.
    assert_eq!(lab.view(DEV_BOB_UPN, &host).await, StatusCode::OK);
    assert_eq!(lab.view(DEV_CAROL_UPN, &host).await, StatusCode::FORBIDDEN);

    // Idle for long enough, it stops; the next push wakes it.
    lab.parts
        .db
        .execute("UPDATE previews SET requested_at = now() - interval '5 hours'")
        .await;
    let desired: DesiredPreviews = data(lab.deployer("GET", list, DEV_DEPLOYER, None).await.json());
    assert!(desired.previews.is_empty());
    let gone = lab.deployer("GET", &files_uri, DEV_DEPLOYER, None).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    let idle: PreviewView = data(lab.json("GET", uri, DEV_BOB_UPN, None).await.json());
    assert_eq!(idle.state, PreviewState::Stopped);
    assert_eq!(start(next).await.state, PreviewState::Waiting);
}

/// A failure of the platform's own is tried again, and the owner then sees the real result.
#[tokio::test]
async fn a_platform_failure_is_replaced_by_the_next_report() {
    let lab = Lab::new().await;
    let app = lab.create("Retry").await;
    let uri = "/api/v1/apps/retry/preview";
    let list = "/deployer/v1/dev/previews";
    let asked = lab.json("POST", uri, DEV_BOB_UPN, Some(json!({}))).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.text);
    let report_uri = format!("{list}/{}", app.app.id);
    for (body, again) in [
        (
            json!({ "state": "failed", "finished": true, "platform_failure": true }),
            true,
        ),
        (json!({ "state": "ready", "finished": true }), false),
    ] {
        let mut body = body;
        body["commit"] = json!(app.draft_commit);
        lab.deployer("POST", &report_uri, DEV_DEPLOYER, Some(body))
            .await;
        let desired: DesiredPreviews =
            data(lab.deployer("GET", list, DEV_DEPLOYER, None).await.json());
        assert_eq!(desired.previews[0].needs_report, again);
        let seen: PreviewView = data(lab.json("GET", uri, DEV_BOB_UPN, None).await.json());
        assert_eq!((seen.finished, seen.platform_failure), (true, again));
    }
}

/// One person's previews and unbuilt releases never take everybody's room.
#[tokio::test]
async fn one_owner_has_only_so_many_previews_and_waiting_builds() {
    let lab = Lab::with(|s| s.builds = agent_devbox_server::apps::Builds::Deployer).await;
    let running = || async {
        let list = "/deployer/v1/dev/previews";
        let all: DesiredPreviews = data(lab.deployer("GET", list, DEV_DEPLOYER, None).await.json());
        let mut slugs: Vec<_> = all.previews.into_iter().map(|p| p.slug).collect();
        slugs.sort();
        slugs
    };
    let names = [
        "One",
        "Second",
        "Third A",
        "Fourth AB",
        "Fifth ABC",
        "Sixth ABCD",
    ];
    let mut slugs = Vec::new();
    for name in names {
        let app = lab.create(name).await.app;
        let uri = format!("/api/v1/apps/{}/preview", app.slug);
        let asked = lab.json("POST", &uri, DEV_BOB_UPN, Some(json!({}))).await;
        assert_eq!(asked.status, StatusCode::OK, "{}", asked.text);
        slugs.push(app.slug);
    }
    let mut newest = slugs[1..].to_vec();
    newest.sort();
    assert_eq!(running().await, newest, "the oldest one stopped");

    // A newer version of an app takes the place of one that still waits for its build.
    lab.deploy_ok(&slugs[0], "r-1").await;
    lab.save(&slugs[0], "s-1", "two").await;
    lab.deploy_ok(&slugs[0], "r-2").await;
    let first = lab.release(&slugs[0], 1).await;
    assert_eq!(first.build, BuildStatus::Failed);
    let to_build = lab.desired(Target::Dev).await.deployments;
    let numbers: Vec<_> = to_build.iter().map(|d| d.release_number).collect();
    assert_eq!(numbers, [2], "the deployer builds only the newer one");
    assert!(first
        .build_message
        .unwrap()
        .contains("release 2, replaced it"));
    for (n, slug) in slugs[1..4].iter().enumerate() {
        lab.deploy_ok(slug, &format!("other-{n}")).await;
    }
    let refused = lab.deploy(&slugs[4], "one-more", None).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);
    assert!(refused.text.contains("still being prepared"));
    // Its own newer version is no extra build.
    lab.save(&slugs[0], "s-2", "three").await;
    lab.deploy_ok(&slugs[0], "r-3").await;
}

/// With `--builds deployer` no pipeline is asked: the dev deployer takes the commit's files,
/// builds in a pod of its own and reports.
#[tokio::test]
async fn the_dev_deployer_builds_a_release_from_its_saved_commit() {
    let lab = Lab::with(|s| s.builds = agent_devbox_server::apps::Builds::Deployer).await;
    let app = lab.create("Pod Build").await.app;
    let commit = lab.save(&app.slug, "save-1", "one").await;
    let release = lab.deploy_ok(&app.slug, "deploy-1").await;
    assert_eq!(release.build, BuildStatus::Running);
    assert!(lab.parts.host.dispatches().is_empty());

    let listed = &lab.desired(Target::Dev).await.deployments[0];
    assert_eq!(listed.template, "mini");
    let build = listed.build.as_ref().expect("a build to do");
    assert_eq!((build.run_id, build.run_attempt), (1, 1));

    // It gets the files of that commit, also after the draft has moved on.
    lab.save(&app.slug, "save-2", "two").await;
    let uri = format!("/deployer/v1/dev/releases/{}/source", release.release_id);
    let source = lab.deployer("GET", &uri, DEV_DEPLOYER, None).await;
    assert_eq!(source.status, StatusCode::OK, "{}", source.text);
    assert_eq!(source.json()["data"]["commit"], commit.as_str());
    let other = lab.deployer("GET", &uri, PROD_DEPLOYER, None).await;
    assert_eq!(other.status, StatusCode::UNAUTHORIZED);

    // Asking for the status does not look for a run, and leaves the build open.
    assert_eq!(lab.release(&app.slug, 1).await.build, BuildStatus::Running);
    let digest = format!("sha256:{}", "a".repeat(64));
    let evidence = |pipeline: &str| {
        json!({"outcome": "imported", "app_id": app.id, "release_id": release.release_id, "image_digest": digest,
            "evidence": {
                "app_id": app.id, "release_id": release.release_id, "repo_id": listed.repo_id,
                "source_commit": commit, "recipe_version": "dev on runtime", "pipeline_commit": pipeline,
                "run_id": 1, "run_attempt": 1, "image_tar_sha256": "0".repeat(64),
                "checks": [{"name": "types", "passed": true}]}})
    };
    let built = "/deployer/v1/dev/built";
    let wrong = lab
        .deployer("POST", built, DEV_DEPLOYER, Some(evidence("main")))
        .await;
    assert!(wrong.status.is_client_error(), "{}", wrong.text);
    let right = lab
        .deployer("POST", built, DEV_DEPLOYER, Some(evidence("deployer")))
        .await;
    assert_eq!(right.status, StatusCode::OK, "{}", right.text);
    assert_eq!(lab.release(&app.slug, 1).await.build, BuildStatus::Built);
    let again = lab.deployer("GET", &uri, DEV_DEPLOYER, None).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND, "it is built already");
}
