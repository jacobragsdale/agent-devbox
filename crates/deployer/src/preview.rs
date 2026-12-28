//! Previews: one running copy of an app's saved work, for its owner, on the dev target.
//!
//! Each preview is one long-lived pod from the template's development image. A push sends the
//! pod new files, so nothing is built or scheduled between an edit and the page. The pod runs
//! under the same walls as a release: no egress, no service account token, no secret, a
//! read-only root. Its objects carry the target label `preview`, so the release logic, which
//! lists by its own target, never sees them.
//!
//! The chart's `previews` NetworkPolicy admits the gateway to the app and this process to the
//! runner. Whatever a runner answers comes from a pod that runs app code: it is bounded here
//! and checked again by the API, and it decides nothing but what the owner is shown.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_devbox_protocol::{
    stamps, DesiredPreview, PreviewReport, PreviewState, SourceSnapshot, Target,
};
use anyhow::{anyhow, bail, Context, Result};
use hmac::{Hmac, Mac};
use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec, DeploymentStrategy};
use k8s_openapi::api::core::v1::{
    Container, ContainerPort, EmptyDirVolumeSource, EnvVar, PodSpec, PodTemplateSpec, Service,
    ServicePort, ServiceSpec, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

use crate::api::{read_bounded, read_token, ApiClient};
use crate::cluster::{Cluster, Kind, Object};
use crate::converge::failure_reason;
use crate::manifests::{
    container_security, host_in_domain, http_probe, ingress_pair, is_app_id, pod_security,
    quantity, resource_requirements, Labels, ManifestConfig, Resources, FIELD_MANAGER,
    LABEL_INSTANCE, LABEL_MANAGED_BY, SERVICE_PORT,
};
use crate::registry::tail;

/// Value of the target label on a preview's objects.
pub const PREVIEW_TARGET: &str = "preview";
/// Where the preview runner serves the app, and where it takes files and reports.
pub const PREVIEW_APP_PORT: i32 = 8080;
pub const PREVIEW_CONTROL_PORT: i32 = 9000;
/// The user of the development image.
const PREVIEW_UID: i64 = 1000;
const TOKEN_DIGEST_ENV: &str = "ADB_PREVIEW_TOKEN_SHA256";

const LIST_WAIT_SECS: u64 = 20;
const REPORT_WAIT_SECS: u64 = 25;
/// Longest a pod may take to answer. A node that has the image needs a few seconds.
const START_LIMIT: Duration = Duration::from_secs(120);
const START_POLL: Duration = Duration::from_millis(100);
/// Two suites, a type check and a picture end well before this, or the runner is stuck.
const REPORT_LIMIT: Duration = Duration::from_secs(300);
/// A screenshot and the checks.
const MAX_REPORT_BYTES: usize = 8 * 1024 * 1024;
const RETRY_BASE: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct PreviewSettings {
    /// Development image of each template, pinned by digest at work.
    pub images: BTreeMap<String, String>,
    pub resources: Resources,
    /// Base URL of a preview's runner. `{name}` is its Service.
    pub runner_url: String,
}

/// Name of every object of one preview. A release's ends in `-r<number>`.
pub fn preview_name(app_id: &str) -> String {
    format!("app-{app_id}-preview")
}

fn selector() -> Labels {
    Labels::from([
        (stamps::LABEL_MANAGED.to_string(), "true".to_string()),
        (stamps::LABEL_TARGET.to_string(), PREVIEW_TARGET.to_string()),
    ])
}

fn labels(app_id: &str) -> Labels {
    let mut labels = selector();
    labels.insert(stamps::LABEL_APP_ID.into(), app_id.into());
    labels.insert(LABEL_MANAGED_BY.into(), FIELD_MANAGER.into());
    labels.insert(LABEL_INSTANCE.into(), preview_name(app_id));
    labels
}

fn pod_selector(app_id: &str) -> Labels {
    let mut labels = selector();
    labels.insert(LABEL_INSTANCE.into(), preview_name(app_id));
    labels
}

fn empty_dir(name: &str, size: &str) -> Volume {
    Volume {
        name: name.into(),
        empty_dir: Some(EmptyDirVolumeSource {
            size_limit: Some(quantity(size)),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn mount(name: &str, path: &str) -> VolumeMount {
    VolumeMount {
        name: name.into(),
        mount_path: path.into(),
        ..Default::default()
    }
}

/// The preview's objects, in the order they are applied. `token_digest` is a SHA-256: the pod
/// can check the controller's token but holds nothing worth reading.
pub fn build_objects(
    cfg: &ManifestConfig,
    settings: &PreviewSettings,
    p: &DesiredPreview,
    image: &str,
    token_digest: &str,
) -> Vec<Object> {
    let name = preview_name(&p.app_id);
    let labels = labels(&p.app_id);
    let annotations = BTreeMap::from([
        (stamps::ANN_SLUG.to_string(), p.slug.clone()),
        (stamps::ANN_HOST.to_string(), p.host.clone()),
    ]);
    let meta = |name: &str| ObjectMeta {
        name: Some(name.to_string()),
        namespace: Some(cfg.namespace.clone()),
        labels: Some(labels.clone()),
        annotations: Some(annotations.clone()),
        ..Default::default()
    };
    let port = |name: &str, number: i32| ContainerPort {
        name: Some(name.into()),
        container_port: number,
        protocol: Some("TCP".into()),
        ..Default::default()
    };
    let service_port = |name: &str, number: i32, to: i32| ServicePort {
        name: Some(name.into()),
        port: number,
        target_port: Some(IntOrString::Int(to)),
        protocol: Some("TCP".into()),
        ..Default::default()
    };
    let container = Container {
        name: "preview".into(),
        image: Some(image.to_string()),
        image_pull_policy: Some("IfNotPresent".into()),
        command: Some(vec!["adb-preview".into()]),
        env: Some(vec![EnvVar {
            name: TOKEN_DIGEST_ENV.into(),
            value: Some(token_digest.to_string()),
            ..Default::default()
        }]),
        ports: Some(vec![
            port("http", PREVIEW_APP_PORT),
            port("control", PREVIEW_CONTROL_PORT),
        ]),
        resources: Some(resource_requirements(&settings.resources)),
        readiness_probe: Some(http_probe(PREVIEW_CONTROL_PORT, 0, 1)),
        liveness_probe: Some(http_probe(PREVIEW_CONTROL_PORT, 10, 10)),
        volume_mounts: Some(vec![mount("work", "/work"), mount("tmp", "/tmp")]),
        security_context: Some(container_security(PREVIEW_UID)),
        ..Default::default()
    };
    let deployment = Deployment {
        metadata: meta(&name),
        spec: Some(DeploymentSpec {
            replicas: Some(1),
            revision_history_limit: Some(0),
            // Two copies of one preview would each hold different files.
            strategy: Some(DeploymentStrategy {
                type_: Some("Recreate".into()),
                ..Default::default()
            }),
            selector: LabelSelector {
                match_labels: Some(pod_selector(&p.app_id)),
                ..Default::default()
            },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels.clone()),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    automount_service_account_token: Some(false),
                    enable_service_links: Some(false),
                    image_pull_secrets: cfg.pull_secrets(),
                    security_context: Some(pod_security(PREVIEW_UID)),
                    // The runner ends its children itself, and a preview holds nothing to save.
                    termination_grace_period_seconds: Some(2),
                    containers: vec![container],
                    volumes: Some(vec![empty_dir("work", "1Gi"), empty_dir("tmp", "256Mi")]),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    };
    let service = Service {
        metadata: meta(&name),
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".into()),
            selector: Some(pod_selector(&p.app_id)),
            ports: Some(vec![
                service_port("http", SERVICE_PORT, PREVIEW_APP_PORT),
                service_port("control", PREVIEW_CONTROL_PORT, PREVIEW_CONTROL_PORT),
            ]),
            // The runner is reached while the pod is not ready yet.
            publish_not_ready_addresses: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let (app, auth) = ingress_pair(cfg, &p.host, &name, &name, &labels, &annotations);
    vec![
        Object::Deployment(deployment),
        Object::Service(service),
        Object::Ingress(auth),
        Object::Ingress(app),
    ]
}

/// What is asked for must become safe object names and a host the gateway guards.
fn problem(cfg: &ManifestConfig, p: &DesiredPreview) -> Option<String> {
    if !is_app_id(&p.app_id) {
        return Some("app_id must be 1-40 lowercase letters and digits".into());
    }
    if !host_in_domain(&p.host, &cfg.apps_domain) {
        return Some(format!("host is not one label under {}", cfg.apps_domain));
    }
    if p.slug.len() > 200 || p.slug.chars().any(char::is_control) {
        return Some("slug is too long or has control characters".into());
    }
    None
}

// ---------------------------------------------------------------------------
// The runner in a preview's pod
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RunnerReport {
    seq: u64,
    #[serde(flatten)]
    report: PreviewReport,
}

enum Answer {
    Report(Box<RunnerReport>),
    /// It has other files, or none since its pod started again.
    OtherCommit,
}

struct Runner<'a> {
    http: &'a reqwest::Client,
    base: String,
    token: String,
}

impl Runner<'_> {
    async fn is_up(&self) -> bool {
        let get = self.http.get(format!("{}/healthz", self.base));
        let answer = get.timeout(Duration::from_secs(2)).send().await;
        answer.is_ok_and(|r| r.status().is_success())
    }

    async fn apply(&self, source: &SourceSnapshot) -> Result<()> {
        let answer = self
            .http
            .post(format!("{}/v1/apply", self.base))
            .bearer_auth(&self.token)
            .json(&json!({"commit": source.commit, "files": source.files}))
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| anyhow!("send files: {}", e.without_url()))?;
        let status = answer.status();
        if !status.is_success() {
            let body = read_bounded(answer, 64 * 1024).await.unwrap_or_default();
            bail!(
                "the preview refused the files ({status}): {}",
                tail(&String::from_utf8_lossy(&body), 300)
            );
        }
        Ok(())
    }

    async fn report(&self, commit: &str, seen: u64, wait: u64) -> Result<Answer> {
        let (wait_text, seen_text) = (wait.to_string(), seen.to_string());
        let answer = self
            .http
            .get(format!("{}/v1/report", self.base))
            .query(&[
                ("commit", commit),
                ("wait", &wait_text),
                ("seen", &seen_text),
            ])
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(wait + 10))
            .send()
            .await
            .map_err(|e| anyhow!("ask for a report: {}", e.without_url()))?;
        let status = answer.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(Answer::OtherCommit);
        }
        let body = read_bounded(answer, MAX_REPORT_BYTES).await?;
        if !status.is_success() {
            bail!("the preview answered {status} for its report");
        }
        let report: RunnerReport = serde_json::from_slice(&body).context("read a report")?;
        if report.report.commit != commit {
            bail!("the preview reported on another commit");
        }
        Ok(Answer::Report(Box::new(report)))
    }
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

struct Worker {
    commit: String,
    task: JoinHandle<bool>,
}

/// Failed attempts at a commit, and when to try again.
struct Retry {
    commit: String,
    attempts: u32,
    after: Instant,
}

#[derive(Default)]
pub struct PreviewWork {
    workers: HashMap<String, Worker>,
    retries: HashMap<String, Retry>,
}

pub struct Previewer {
    pub api: ApiClient,
    pub cluster: Arc<dyn Cluster>,
    pub cfg: ManifestConfig,
    pub settings: PreviewSettings,
    /// The deployer's own token file. Each runner's token is derived from it.
    pub token_file: PathBuf,
    http: reqwest::Client,
}

impl Previewer {
    pub fn new(
        api: ApiClient,
        cluster: Arc<dyn Cluster>,
        cfg: ManifestConfig,
        settings: PreviewSettings,
        token_file: PathBuf,
    ) -> Result<Self> {
        if cfg.target != Target::Dev {
            bail!("previews run on the dev target only");
        }
        // Runners are in this cluster, so a proxy set for GitHub or the API is not for them.
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .build()?;
        Ok(Self {
            api,
            cluster,
            cfg,
            settings,
            token_file,
            http,
        })
    }

    /// Until the process stops.
    pub async fn run(self: Arc<Self>) {
        let (mut cursor, mut work) = (String::new(), PreviewWork::default());
        loop {
            match self.api.previews(&cursor, LIST_WAIT_SECS).await {
                // Without a list nothing starts and, above all, nothing stops.
                Err(e) => {
                    tracing::error!(detail = %format!("{e:#}"), "previews: nothing changed");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Ok(desired) => {
                    cursor = desired.cursor;
                    self.pass(&desired.previews, &mut work).await;
                }
            }
        }
    }

    /// Stops what is not asked for, and sees to every preview that is.
    pub async fn pass(self: &Arc<Self>, desired: &[DesiredPreview], work: &mut PreviewWork) {
        let wanted: HashSet<&str> = desired.iter().map(|p| p.app_id.as_str()).collect();
        work.retries.retain(|id, _| wanted.contains(id.as_str()));
        work.workers.retain(|id, worker| {
            let keep = wanted.contains(id.as_str());
            if !keep {
                worker.task.abort();
            }
            keep
        });
        if let Err(e) = self.remove_unwanted(&wanted).await {
            tracing::error!(detail = %format!("{e:#}"), "previews: could not remove one");
        }
        for p in desired {
            if let Some(why) = problem(&self.cfg, p) {
                tracing::warn!(app = %p.app_id.escape_debug(), detail = %why, "preview refused");
                continue;
            }
            self.see_to(p, work).await;
        }
    }

    async fn see_to(self: &Arc<Self>, p: &DesiredPreview, work: &mut PreviewWork) {
        if let Some(worker) = work.workers.get(&p.app_id) {
            if worker.commit == p.commit && !worker.task.is_finished() {
                return;
            }
        }
        if let Some(worker) = work.workers.remove(&p.app_id) {
            if worker.task.is_finished() {
                let ok = worker.task.await.unwrap_or(false);
                let retry = work.retries.get(&p.app_id);
                let before = retry.filter(|r| r.commit == worker.commit);
                let attempts = before.map_or(0, |r| r.attempts) + 1;
                if ok {
                    work.retries.remove(&p.app_id);
                } else {
                    let delay = RETRY_BASE * 2u32.pow(attempts.min(7) - 1);
                    let after = Instant::now() + delay.min(RETRY_MAX);
                    let commit = worker.commit;
                    let retry = Retry {
                        commit,
                        attempts,
                        after,
                    };
                    work.retries.insert(p.app_id.clone(), retry);
                }
            } else {
                // The owner pushed again: only the newest commit matters.
                worker.task.abort();
            }
        }
        let waits = |r: &Retry| r.commit == p.commit && Instant::now() < r.after;
        if work.retries.get(&p.app_id).is_some_and(waits) {
            return;
        }
        let (previewer, preview) = (self.clone(), p.clone());
        let task = tokio::spawn(async move { previewer.show(&preview).await });
        let commit = p.commit.clone();
        work.workers
            .insert(p.app_id.clone(), Worker { commit, task });
    }

    async fn remove_unwanted(&self, wanted: &HashSet<&str>) -> Result<()> {
        // The Deployment goes last, so that a removal cut short is found again.
        for object in self.cluster.list(Kind::Deployment, &selector()).await? {
            let Some(app_id) = object.label(stamps::LABEL_APP_ID) else {
                continue;
            };
            if wanted.contains(app_id) || object.name() != preview_name(app_id) {
                continue;
            }
            let name = object.name();
            let auth = crate::manifests::auth_ingress_name(name);
            self.cluster.delete(Kind::Ingress, name).await?;
            self.cluster.delete(Kind::Ingress, &auth).await?;
            self.cluster.delete(Kind::Service, name).await?;
            self.cluster.delete(Kind::Deployment, name).await?;
            tracing::info!(app = %app_id, "preview stopped");
        }
        Ok(())
    }

    /// Brings one preview to `p.commit` and passes its reports on. `false`: try again later.
    async fn show(&self, p: &DesiredPreview) -> bool {
        let Err(e) = self.try_show(p).await else {
            return true;
        };
        let detail = format!("{e:#}");
        tracing::error!(app = %p.app_id, detail = %detail, "preview failed");
        // The agent waits for an answer. This one says that its code is not the reason.
        let report = PreviewReport {
            commit: p.commit.clone(),
            state: PreviewState::Failed,
            message: Some(format!(
                "The preview could not run. The app's code is not the reason, and the work is saved. {}",
                tail(&detail, 300)
            )),
            checks: vec![],
            finished: true,
            screenshot_b64: None,
        };
        if p.needs_report {
            if let Err(e) = self.api.post_preview(&p.app_id, &report).await {
                tracing::error!(app = %p.app_id, detail = %format!("{e:#}"), "report not taken");
            }
        }
        false
    }

    async fn try_show(&self, p: &DesiredPreview) -> Result<()> {
        let secret = read_token(&self.token_file).await?;
        let runner = Runner {
            http: &self.http,
            base: self
                .settings
                .runner_url
                .replace("{name}", &preview_name(&p.app_id)),
            token: runner_token(&secret, &p.app_id)?,
        };
        if !p.needs_report {
            // Settled earlier. All there is to see to is a pod that lost its files.
            if let Ok(Answer::Report(_)) = runner.report(&p.commit, 0, 0).await {
                return Ok(());
            }
        }
        let image =
            self.settings.images.get(&p.template).with_context(|| {
                format!("previews of the template `{}` are not set up", p.template)
            })?;
        let digest = hex::encode(Sha256::digest(runner.token.as_bytes()));
        for object in build_objects(&self.cfg, &self.settings, p, image, &digest) {
            self.cluster.apply(&object).await?;
        }
        self.wait_until_up(&runner, &p.app_id).await?;

        let (started, mut seen, mut sent) = (Instant::now(), 0, 0);
        while started.elapsed() < REPORT_LIMIT {
            match runner.report(&p.commit, seen, REPORT_WAIT_SECS).await {
                Ok(Answer::OtherCommit) if sent < 3 => {
                    sent += 1;
                    let source = self.api.preview_source(&p.app_id).await?;
                    if source.commit != p.commit {
                        return Ok(()); // The owner pushed again; the next list says so.
                    }
                    runner.apply(&source).await?;
                }
                Ok(Answer::OtherCommit) => bail!("the preview does not keep the files it is sent"),
                Ok(Answer::Report(news)) if news.seq != seen => {
                    seen = news.seq;
                    self.api.post_preview(&p.app_id, &news.report).await?;
                    if news.report.finished {
                        return Ok(());
                    }
                }
                Ok(Answer::Report(_)) => {}
                // The pod may have been stopped or moved; its next life starts without files.
                Err(e) => {
                    tracing::warn!(app = %p.app_id, detail = %format!("{e:#}"), "no report");
                    self.wait_until_up(&runner, &p.app_id).await?;
                    seen = 0;
                }
            }
        }
        bail!(
            "the checks did not end in {} seconds",
            REPORT_LIMIT.as_secs()
        )
    }

    async fn wait_until_up(&self, runner: &Runner<'_>, app_id: &str) -> Result<()> {
        let started = Instant::now();
        let mut looked = started;
        while !runner.is_up().await {
            if started.elapsed() > START_LIMIT {
                bail!("its pod did not start in {} seconds", START_LIMIT.as_secs());
            }
            if looked.elapsed() > Duration::from_secs(3) {
                looked = Instant::now();
                if let Some(why) = self.start_problem(app_id).await? {
                    bail!("its pod does not start: {why}");
                }
            }
            tokio::time::sleep(START_POLL).await;
        }
        Ok(())
    }

    async fn start_problem(&self, app_id: &str) -> Result<Option<String>> {
        let name = preview_name(app_id);
        let Some(Object::Deployment(d)) = self.cluster.get(Kind::Deployment, &name).await? else {
            return Ok(None);
        };
        let pods = self.cluster.pods(&pod_selector(app_id)).await?;
        Ok(failure_reason(&d, &pods.iter().collect::<Vec<_>>()))
    }
}

/// A token for one preview's runner only. Nothing about the deployer's own follows from it.
fn runner_token(secret: &str, app_id: &str) -> Result<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .map_err(|_| anyhow!("the deployer's token cannot be used as a key"))?;
    mac.update(b"preview-runner:");
    mac.update(app_id.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::manifests::managed_selector;
    use crate::manifests::tests::config;
    use crate::memory::MemoryCluster;
    use agent_devbox_protocol::{Envelope, SourceFile};
    use axum::extract::{Path, Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::Value;

    /// The API and one runner, as far as the loop sees them.
    #[derive(Default)]
    struct World {
        /// The commit the owner asked for, whose files the API hands out.
        draft: String,
        up: bool,
        /// The commit the runner holds, and how far its work is.
        held: Option<String>,
        seq: u64,
        applied: Vec<String>,
        tokens: Vec<String>,
        reports: Vec<PreviewReport>,
    }
    type Shared = Arc<Mutex<World>>;

    fn token(headers: &HeaderMap) -> String {
        headers["authorization"].to_str().unwrap().to_string()
    }

    async fn runner_report(
        State(w): State<Shared>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Response {
        let mut w = w.lock().unwrap();
        w.tokens.push(token(&headers));
        if w.held.as_ref() != Some(&q["commit"]) {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "not_current"}))).into_response();
        }
        w.seq = (w.seq + 1).min(2);
        let done = w.seq == 2;
        let state = if done { "ready" } else { "building" };
        Json(json!({"seq": w.seq, "commit": q["commit"], "state": state, "finished": done}))
            .into_response()
    }

    async fn runner_apply(State(w): State<Shared>, Json(body): Json<Value>) -> StatusCode {
        let mut w = w.lock().unwrap();
        let commit = body["commit"].as_str().unwrap().to_string();
        assert_eq!(body["files"][0]["path"], "app.py");
        w.applied.push(commit.clone());
        (w.held, w.seq) = (Some(commit), 0);
        StatusCode::ACCEPTED
    }

    async fn world() -> (
        Shared,
        Arc<MemoryCluster>,
        Arc<Previewer>,
        tempfile::TempDir,
    ) {
        let w: Shared = Arc::default();
        w.lock().unwrap().up = true;
        let router = Router::new()
            .route(
                "/runner/{name}/healthz",
                get(|State(w): State<Shared>| async move {
                    if w.lock().unwrap().up {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }),
            )
            .route("/runner/{name}/v1/apply", post(runner_apply))
            .route("/runner/{name}/v1/report", get(runner_report))
            .route(
                "/deployer/v1/dev/previews/{app_id}/source",
                get(|State(w): State<Shared>| async move {
                    let commit = w.lock().unwrap().draft.clone();
                    Json(Envelope::ok(json!({
                        "app_id": "a1b2", "slug": "sales", "commit": commit,
                        "template": "dashboard", "template_version": "1.0.0",
                        "tree_digest": "t", "frozen": [],
                        "files": [SourceFile { path: "app.py".into(), executable: false, content_b64: String::new() }],
                    })))
                }),
            )
            .route(
                "/deployer/v1/dev/previews/{app_id}",
                post(
                    |State(w): State<Shared>,
                     Path(app_id): Path<String>,
                     Json(report): Json<PreviewReport>| async move {
                        assert_eq!(app_id, "a1b2");
                        w.lock().unwrap().reports.push(report);
                        Json(Envelope::ok(json!({})))
                    },
                ),
            )
            .with_state(w.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "deployer-token").unwrap();
        let cluster = Arc::new(MemoryCluster::new());
        let settings = PreviewSettings {
            images: BTreeMap::from([(
                "dashboard".into(),
                "registry.example.com/dashboard-dev:1".into(),
            )]),
            resources: Resources::default(),
            runner_url: format!("{base}/runner/{{name}}"),
        };
        let api = ApiClient::new(&base, token_file.clone(), Target::Dev).unwrap();
        let previewer = Previewer::new(
            api,
            cluster.clone(),
            config(Target::Dev),
            settings,
            token_file,
        );
        (w, cluster, Arc::new(previewer.unwrap()), dir)
    }

    fn preview(commit: &str, needs_report: bool) -> DesiredPreview {
        DesiredPreview {
            app_id: "a1b2".into(),
            slug: "sales".into(),
            commit: commit.into(),
            template: "dashboard".into(),
            template_version: "1.0.0".into(),
            host: "sales-preview.apps.example.com".into(),
            needs_report,
        }
    }

    /// Waits for the worker, whose result the next pass takes.
    async fn settle(work: &PreviewWork) {
        while !work.workers["a1b2"].task.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn assert_ready(w: &Shared) {
        let last = w.lock().unwrap().reports.last().cloned().unwrap();
        assert_eq!(
            (last.state, last.message),
            (PreviewState::Ready, None::<String>)
        );
    }

    #[test]
    fn a_preview_pod_has_a_releases_walls_and_only_a_digest_of_its_token() {
        let mut cfg = config(Target::Dev);
        cfg.image_pull_secrets = vec!["pull".into()];
        let settings = PreviewSettings {
            images: BTreeMap::new(),
            resources: Resources::default(),
            runner_url: String::new(),
        };
        let objects = build_objects(&cfg, &settings, &preview("c1", true), "img@sha256:0", "dd");
        let value = serde_json::to_value(&objects).unwrap();
        let pod = &value[0]["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["securityContext"]["runAsNonRoot"], true);
        let container = &pod["containers"][0];
        assert_eq!(container["securityContext"]["readOnlyRootFilesystem"], true);
        assert_eq!(
            container["securityContext"]["capabilities"]["drop"][0],
            "ALL"
        );
        assert_eq!(
            container["env"],
            json!([{"name": "ADB_PREVIEW_TOKEN_SHA256", "value": "dd"}])
        );
        for volume in pod["volumes"].as_array().unwrap() {
            assert!(volume["emptyDir"]["sizeLimit"].is_string(), "{volume}");
        }
        for object in &objects {
            assert_eq!(object.label(stamps::LABEL_TARGET), Some("preview"));
            assert_eq!(object.label(stamps::LABEL_APP_ID), Some("a1b2"));
        }
        // The release logic lists by this, and must never find a preview.
        let of_releases = managed_selector(Target::Dev);
        assert_ne!(
            of_releases[stamps::LABEL_TARGET],
            selector()[stamps::LABEL_TARGET]
        );
        // `/` goes through the gateway's own rules, `/_adb/` to the API without them.
        let by_name = |name: &str| objects.iter().rfind(|o| o.name() == name).unwrap();
        let middlewares = "traefik.ingress.kubernetes.io/router.middlewares";
        let app = by_name("app-a1b2-preview");
        let auth = by_name("app-a1b2-preview-adb");
        assert_eq!(
            app.annotation(middlewares),
            Some("adb-forward-auth@kubernetescrd")
        );
        assert_eq!(
            auth.annotation(middlewares),
            Some("adb-callback-headers@kubernetescrd")
        );
    }

    #[tokio::test]
    async fn a_push_is_shown_reported_and_followed_by_the_next() {
        let (w, cluster, previewer, _dir) = world().await;
        let mut work = PreviewWork::default();
        w.lock().unwrap().draft = "c1".into();
        previewer.pass(&[preview("c1", true)], &mut work).await;
        settle(&work).await;
        assert_ready(&w);
        {
            let w = w.lock().unwrap();
            assert_eq!(w.applied, ["c1"]);
            let states: Vec<_> = w.reports.iter().map(|r| (r.state, r.finished)).collect();
            assert_eq!(
                states,
                [(PreviewState::Building, false), (PreviewState::Ready, true)]
            );
            // Its own token, not the deployer's.
            let own = runner_token("deployer-token", "a1b2").unwrap();
            assert_ne!(own, runner_token("deployer-token", "a1b3").unwrap());
            assert!(w.tokens.iter().all(|t| *t == format!("Bearer {own}")));
        }
        assert_eq!(cluster.names(Kind::Deployment), ["app-a1b2-preview"]);
        assert_eq!(cluster.names(Kind::Ingress).len(), 2);

        cluster.clear_writes();
        w.lock().unwrap().draft = "c2".into();
        previewer.pass(&[preview("c2", true)], &mut work).await;
        settle(&work).await;
        assert_ready(&w);
        assert_eq!(w.lock().unwrap().applied, ["c1", "c2"]);
        assert_eq!(cluster.writes(), Vec::<String>::new(), "the pod stays");
    }

    #[tokio::test]
    async fn a_pod_that_lost_its_files_gets_them_again() {
        let (w, _cluster, previewer, _dir) = world().await;
        let mut work = PreviewWork::default();
        w.lock().unwrap().draft = "c1".into();
        previewer.pass(&[preview("c1", true)], &mut work).await;
        settle(&work).await;
        assert_ready(&w);
        // Settled: nothing is sent again.
        previewer.pass(&[preview("c1", false)], &mut work).await;
        settle(&work).await;
        assert_ready(&w);
        assert_eq!(w.lock().unwrap().applied, ["c1"]);
        // The pod was moved to another node.
        w.lock().unwrap().held = None;
        previewer.pass(&[preview("c1", false)], &mut work).await;
        settle(&work).await;
        assert_ready(&w);
        assert_eq!(w.lock().unwrap().applied, ["c1", "c1"]);
    }

    #[tokio::test]
    async fn a_preview_nobody_asks_for_is_removed_and_a_release_is_not() {
        let (w, cluster, previewer, _dir) = world().await;
        let release = crate::manifests::build_deployment(
            &config(Target::Dev),
            &crate::manifests::tests::desired("a1b2", 1, 1),
            &crate::manifests::tests::digest('a'),
            1,
        );
        cluster.insert(Object::Deployment(release));
        let mut work = PreviewWork::default();
        w.lock().unwrap().draft = "c1".into();
        previewer.pass(&[preview("c1", true)], &mut work).await;
        settle(&work).await;
        assert_ready(&w);
        previewer.pass(&[], &mut work).await;
        assert_eq!(cluster.names(Kind::Deployment), ["app-a1b2-r1"]);
        assert!(cluster.names(Kind::Ingress).is_empty());
        assert!(cluster.names(Kind::Service).is_empty());
        assert!(work.workers.is_empty());
    }

    #[tokio::test]
    async fn a_preview_that_cannot_run_says_it_is_not_the_code_and_is_not_hammered() {
        let (w, _cluster, previewer, _dir) = world().await;
        let mut work = PreviewWork::default();
        let mut p = preview("c1", true);
        p.template = "unknown".into();
        previewer.pass(std::slice::from_ref(&p), &mut work).await;
        settle(&work).await;
        let message = w.lock().unwrap().reports[0].message.clone().unwrap();
        assert!(message.contains("The app's code is not the reason"));
        assert!(message.contains("`unknown` are not set up"), "{message}");
        previewer.pass(std::slice::from_ref(&p), &mut work).await;
        assert!(work.workers.is_empty(), "it waits before it tries again");
        assert_eq!(w.lock().unwrap().reports.len(), 1);

        // A host outside the gateway's domain never becomes a route.
        let mut outside = preview("c1", true);
        outside.host = "sales.example.org".into();
        work = PreviewWork::default();
        previewer.pass(&[outside], &mut work).await;
        assert!(work.workers.is_empty());
    }
}
