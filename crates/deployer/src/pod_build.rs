//! Builds a release in this cluster: `--artifact-source pod`.
//!
//! A new pod gets the release's saved commit and nothing else, runs the same steps and checks
//! as a preview, and is removed. It is never the owner's preview pod, which has seen other
//! versions of the code: a release follows from its own commit alone.
//!
//! The runner records the built pages before any of the app's code runs, and the backend's
//! files come from the API, so what the code does in the pod cannot change what is
//! published. What a pod claims about its checks is worth what the app's own tests are worth,
//! as in any pipeline that runs them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_devbox_protocol::{
    stamps, BuildEvidence, BuildRef, CheckResult, DesiredDeployment, PreviewCheckState,
    PreviewReport, PreviewState, SourceSnapshot,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use chrono::Utc;
use sha2::{Digest, Sha256};

use crate::api::{read_token, ApiClient};
use crate::artifacts::{sha256_file, ArtifactSource, Fetched, ImportError};
use crate::cluster::{Cluster, Kind};
use crate::image::{add_layer, is_plain_path, layer};
use crate::manifests::{release_name, ManifestConfig};
use crate::preview::{
    kind_selector, runner_http, runner_token, Answer, PreviewSettings, Runner, Workload, POD_LOST,
    REPORT_PAUSE,
};
use crate::registry::Registry;

/// Value of the target label on a build's objects.
pub const BUILD_TARGET: &str = "build";
/// Stands for the pipeline's commit: the API lists such a build under this name.
const PIPELINE: &str = "deployer";
const BUILD_LIMIT: Duration = Duration::from_secs(300);
/// Where the runtime image looks for the app (pipeline/recipe/Dockerfile).
const BACKEND_FROM: &str = "backend/app/";
const PAGES_TO: &str = "app/frontend/dist/";

pub struct PodBuilds {
    pub api: ApiClient,
    pub cluster: Arc<dyn Cluster>,
    pub registry: Arc<dyn Registry>,
    pub cfg: ManifestConfig,
    /// The development images and the size of a pod, as for previews.
    pub settings: PreviewSettings,
    /// Runtime image of each template, pinned by digest at work.
    pub runtime_images: BTreeMap<String, String>,
    pub token_file: PathBuf,
    pub work_dir: PathBuf,
}

/// The folder a runtime image is kept in, so it is downloaded once.
fn image_dir(work_dir: &Path, reference: &str) -> PathBuf {
    let name = hex::encode(&Sha256::digest(reference.as_bytes())[..12]);
    work_dir.join(format!("runtime-{name}"))
}

fn check_results(report: &PreviewReport) -> Vec<CheckResult> {
    let result = |name: &str, passed, detail: &str| CheckResult {
        name: name.to_string(),
        passed,
        detail: detail.to_string(),
    };
    let mut checks: Vec<CheckResult> = report
        .checks
        .iter()
        .map(|c| result(&c.name, c.state == PreviewCheckState::Passed, &c.detail))
        .collect();
    if report.state != PreviewState::Ready && checks.iter().all(|c| c.passed) {
        checks.push(result(
            "start",
            false,
            report.message.as_deref().unwrap_or(""),
        ));
    }
    checks
}

/// What a failed release says: the first check that failed, with its reason.
fn failure(checks: &[CheckResult]) -> Option<String> {
    let first = checks
        .iter()
        .filter(|c| !c.passed)
        .max_by_key(|c| !c.detail.is_empty())?;
    Some(format!("{} failed. {}", first.name, first.detail))
}

impl PodBuilds {
    async fn runtime_image(&self, template: &str) -> Result<PathBuf> {
        let reference = self
            .runtime_images
            .get(template)
            .with_context(|| format!("no --runtime-image for the template `{template}`"))?;
        let dir = image_dir(&self.work_dir, reference);
        if !dir.is_dir() {
            // Under its own name only when it is whole.
            let partial = tempfile::Builder::new()
                .prefix("import-")
                .tempdir_in(&self.work_dir)?;
            let fresh = partial.path().join("image");
            self.registry.pull(reference, &fresh).await?;
            std::fs::rename(&fresh, &dir).context("keep the runtime image")?;
        }
        Ok(dir)
    }

    async fn clear(&self) -> Result<()> {
        remove_builds(self.cluster.as_ref()).await
    }

    /// Runs the commit in its own pod: the last report, and the built pages. `None` when the
    /// pod had the files and was started again, which the app's own work can cause.
    async fn run(
        &self,
        d: &DesiredDeployment,
        source: &SourceSnapshot,
    ) -> Result<Option<(PreviewReport, BTreeMap<String, Vec<u8>>)>, ImportError> {
        let image = self
            .settings
            .images
            .get(&d.template)
            .with_context(|| format!("no --preview-image for the template `{}`", d.template))?;
        let name = format!("{}-build", release_name(&d.app_id, d.release_number));
        let http = runner_http()?;
        let runner = Runner {
            http: &http,
            base: self.settings.runner_url.replace("{name}", &name),
            token: runner_token(&read_token(&self.token_file).await?, &name)?,
        };
        let workload = Workload {
            kind: BUILD_TARGET,
            app_id: &d.app_id,
            name: &name,
            image,
            resources: &self.settings.resources,
            annotations: BTreeMap::from([(
                stamps::ANN_RELEASE_ID.to_string(),
                d.release_id.clone(),
            )]),
            token_digest: &runner.token_digest(),
        };
        for object in workload.objects(&self.cfg) {
            self.cluster.apply(&object).await?;
        }
        let up = || runner.wait_until_up(self.cluster.as_ref(), BUILD_TARGET, &name);
        up().await?;
        runner.apply(source).await?;
        let (started, mut seen) = (Instant::now(), 0);
        while started.elapsed() < BUILD_LIMIT {
            let news = match runner.report(&source.commit, seen, 25).await {
                Ok(Answer::Report(news)) => news,
                Ok(Answer::OtherCommit) => return Ok(None),
                Err(e) => {
                    tracing::warn!(pod = %name, detail = %format!("{e:#}"), "no report");
                    tokio::time::sleep(REPORT_PAUSE).await;
                    up().await?;
                    seen = 0;
                    continue;
                }
            };
            seen = news.seq;
            if news.report.finished {
                let built = news.report.state == PreviewState::Ready;
                let pages = if built {
                    runner.pages(&source.commit).await?
                } else {
                    BTreeMap::new()
                };
                return Ok(Some((news.report, pages)));
            }
        }
        let limit = BUILD_LIMIT.as_secs();
        Err(anyhow!("the checks did not end in {limit} seconds").into())
    }
}

/// Removes every build pod. Builds run one at a time, so any other is a leftover.
pub async fn remove_builds(cluster: &dyn Cluster) -> Result<()> {
    let selector = kind_selector(BUILD_TARGET);
    for object in cluster.list(Kind::Deployment, &selector).await? {
        cluster.delete(Kind::Service, object.name()).await?;
        cluster.delete(Kind::Deployment, object.name()).await?;
    }
    Ok(())
}

/// The app's files where the runtime image expects them.
fn app_files(
    source: &SourceSnapshot,
    pages: BTreeMap<String, Vec<u8>>,
) -> Result<BTreeMap<String, Vec<u8>>, ImportError> {
    let reject = |why: String| Err(ImportError::Rejected(why));
    let mut files = BTreeMap::new();
    for f in &source.files {
        if f.path.starts_with(BACKEND_FROM) {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&f.content_b64)
                .context("read the release's files")?;
            files.insert(format!("app/{}", f.path), bytes);
        }
    }
    if !pages.contains_key("index.html") {
        return reject("the build made no index.html".into());
    }
    for (path, bytes) in pages {
        if !is_plain_path(&path) {
            return reject("the build made a file with a name an image cannot hold".into());
        }
        files.insert(format!("{PAGES_TO}{path}"), bytes);
    }
    Ok(files)
}

#[async_trait]
impl ArtifactSource for PodBuilds {
    async fn fetch(
        &self,
        d: &DesiredDeployment,
        build: &BuildRef,
        scratch: &Path,
    ) -> Result<Fetched, ImportError> {
        let source = self.api.release_source(&d.release_id).await?;
        if source.commit != d.source_commit {
            return Err(ImportError::Rejected(
                "the API sent files of another commit".into(),
            ));
        }
        let base = self.runtime_image(&d.template).await?;
        self.clear().await?;
        let mut ran = self.run(d, &source).await;
        if matches!(ran, Ok(None)) {
            self.clear().await?;
            ran = self.run(d, &source).await;
        }
        if let Err(e) = self.clear().await {
            tracing::error!(detail = %format!("{e:#}"), "a build pod was left behind");
        }
        let (report, pages) = ran?.ok_or_else(|| ImportError::Rejected(format!("{POD_LOST}.")))?;
        let checks = check_results(&report);
        if let Some(why) = failure(&checks) {
            return Err(ImportError::Rejected(why));
        }

        let now = Utc::now();
        let layer = layer(&app_files(&source, pages)?, now.timestamp().unsigned_abs())?;
        let label = |name: &str| format!("io.agent-devbox.{name}");
        let labels = BTreeMap::from([
            (
                "org.opencontainers.image.revision".to_string(),
                source.commit.clone(),
            ),
            (label("app-id"), d.app_id.clone()),
            (label("release-id"), d.release_id.clone()),
        ]);
        let (image_tar, evidence_json) = (scratch.join("image.tar"), scratch.join("evidence.json"));
        let (out, created) = (image_tar.clone(), now.to_rfc3339());
        let image_tar_sha256 = tokio::task::spawn_blocking(move || {
            add_layer(&base, &layer, &labels, &created, &out)?;
            anyhow::Ok(sha256_file(&out)?)
        })
        .await
        .context("assemble the image")??;
        let evidence = BuildEvidence {
            app_id: d.app_id.clone(),
            release_id: d.release_id.clone(),
            repo_id: d.repo_id,
            source_commit: source.commit,
            // What the release was built with and on.
            recipe_version: format!(
                "{} on {}",
                self.settings.images[&d.template], self.runtime_images[&d.template]
            ),
            pipeline_commit: PIPELINE.into(),
            run_id: build.run_id,
            run_attempt: build.run_attempt,
            image_tar_sha256,
            checks,
        };
        std::fs::write(
            &evidence_json,
            serde_json::to_vec(&evidence).context("write evidence.json")?,
        )
        .context("write evidence.json")?;
        Ok(Fetched {
            image_tar,
            evidence_json,
            pipeline_commit: Some(PIPELINE.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::artifacts::import_build;
    use crate::artifacts::tests::importing;
    use crate::image::tests::unpack;
    use crate::manifests::tests::config;
    use crate::manifests::Resources;
    use crate::memory::{MemoryCluster, MemoryRegistry};
    use agent_devbox_protocol::{BuiltOutcome, Envelope, SourceFile, Target};
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{json, Value};

    struct World {
        report: Value,
        pages: Value,
        applied: Vec<Value>,
        pods_while_running: Vec<String>,
        cluster: Arc<MemoryCluster>,
    }
    type Shared = Arc<Mutex<World>>;

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    fn file(path: &str, text: &str) -> SourceFile {
        SourceFile {
            path: path.into(),
            executable: false,
            content_b64: b64(text),
        }
    }

    async fn builds(
        report: Value,
        pages: Value,
    ) -> (Shared, PodBuilds, Arc<MemoryRegistry>, tempfile::TempDir) {
        let cluster = Arc::new(MemoryCluster::new());
        let w: Shared = Arc::new(Mutex::new(World {
            report,
            pages,
            applied: vec![],
            pods_while_running: vec![],
            cluster: cluster.clone(),
        }));
        let commit = importing("a1b2", 3).source_commit;
        let router = Router::new()
            .route("/runner/{name}/healthz", get(|| async { StatusCode::OK }))
            .route(
                "/runner/{name}/v1/apply",
                post(|State(w): State<Shared>, Json(body): Json<Value>| async move {
                    let mut w = w.lock().unwrap();
                    w.applied.push(body);
                    w.pods_while_running = w.cluster.names(Kind::Deployment);
                    StatusCode::ACCEPTED
                }),
            )
            .route(
                "/runner/{name}/v1/report",
                get(|State(w): State<Shared>| async move {
                    let report = w.lock().unwrap().report.clone();
                    let status = match report["lost"].as_bool() {
                        Some(true) => StatusCode::NOT_FOUND,
                        _ => StatusCode::OK,
                    };
                    (status, Json(report))
                }),
            )
            .route(
                "/runner/{name}/v1/pages",
                get(|State(w): State<Shared>| async move {
                    let pages = w.lock().unwrap().pages.clone();
                    let status = match pages["error"].as_str() {
                        Some("too_large") => StatusCode::PAYLOAD_TOO_LARGE,
                        Some(_) => StatusCode::CONFLICT,
                        None => StatusCode::OK,
                    };
                    (status, Json(pages))
                }),
            )
            .route(
                "/deployer/v1/dev/releases/{id}/source",
                get(move || async move {
                    Json(Envelope::ok(json!({
                        "commit": commit, "tree_digest": "t",
                        "files": [file("backend/app/main.py", "app"), file("backend/tests/test_api.py", "test"),
                                  file("frontend/src/app.tsx", "page")],
                    })))
                }),
            )
            .with_state(w.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "deployer-token").unwrap();
        let registry = Arc::new(MemoryRegistry::new());
        let image = |name: &str| BTreeMap::from([("dashboard".to_string(), name.to_string())]);
        let builds = PodBuilds {
            api: ApiClient::new(&base, token_file.clone(), Target::Dev).unwrap(),
            cluster,
            registry: registry.clone(),
            cfg: config(Target::Dev),
            settings: PreviewSettings {
                images: image("dev@sha256:1"),
                resources: Resources::default(),
                runner_url: format!("{base}/runner/{{name}}"),
            },
            runtime_images: image("runtime@sha256:2"),
            token_file,
            work_dir: dir.path().to_path_buf(),
        };
        (w, builds, registry, dir)
    }

    fn report(state: &str, checks: Value) -> Value {
        let commit = importing("a1b2", 3).source_commit;
        json!({"seq": 1, "commit": commit, "state": state, "finished": true, "checks": checks})
    }

    fn pages() -> Value {
        json!({"files": [file("index.html", "<html>"), file("assets/a.js", "js")]})
    }

    #[tokio::test]
    async fn a_release_is_built_in_its_own_pod_and_becomes_one_layer() {
        let checks = json!([{"name": "page tests", "state": "passed"}]);
        let (w, builds, registry, dir) = builds(report("ready", checks), pages()).await;
        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let d = importing("a1b2", 3);
        let fetched = builds
            .fetch(&d, d.build.as_ref().unwrap(), &scratch)
            .await
            .unwrap();
        let image = unpack(&std::fs::read(&fetched.image_tar).unwrap());
        let layer = image
            .values()
            .find(|b| b.get(257..262) == Some(b"ustar"))
            .expect("the app's layer");
        let files = unpack(layer);
        assert_eq!(files["app/backend/app/main.py"], b"app");
        assert_eq!(files["app/frontend/dist/index.html"], b"<html>");
        assert!(!files
            .keys()
            .any(|p| p.contains("test") || p.contains("src")));
        {
            let w = w.lock().unwrap();
            assert_eq!(w.applied.len(), 1);
            assert_eq!(w.pods_while_running, ["app-a1b2-r3-build"]);
            assert!(
                w.cluster.names(Kind::Deployment).is_empty(),
                "it is removed"
            );
            assert!(w.cluster.names(Kind::Service).is_empty());
        }

        let outcome = import_build(&d, &builds, registry.as_ref(), dir.path())
            .await
            .unwrap();
        let BuiltOutcome::Imported(built) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(built.evidence.pipeline_commit, "deployer");
        assert_eq!(
            built.evidence.recipe_version,
            "dev@sha256:1 on runtime@sha256:2"
        );
        assert_eq!(registry.pushes(), ["a1b2:r3"]);
    }

    #[tokio::test]
    async fn a_failed_check_is_the_owners_answer_and_nothing_is_pushed() {
        let checks = json!([
            {"name": "types", "state": "failed", "detail": "src/app.tsx:3: no such name"},
            {"name": "page tests", "state": "skipped"},
        ]);
        for (state, checks, expected) in [
            ("ready", checks, "types failed. src/app.tsx:3: no such name"),
            ("failed", json!([]), "start failed. "),
        ] {
            let (w, builds, registry, dir) = builds(report(state, checks), pages()).await;
            let d = importing("a1b2", 3);
            let outcome = import_build(&d, &builds, registry.as_ref(), dir.path())
                .await
                .unwrap();
            let BuiltOutcome::Failed(failed) = outcome else {
                panic!("{outcome:?}");
            };
            assert_eq!(failed.message, expected);
            assert!(registry.pushes().is_empty());
            assert!(w.lock().unwrap().cluster.names(Kind::Deployment).is_empty());
        }
    }

    #[tokio::test]
    async fn an_app_that_ends_its_build_pod_is_tried_once_more_and_told() {
        let (w, builds, registry, dir) = builds(json!({"lost": true}), pages()).await;
        let d = importing("a1b2", 3);
        let outcome = import_build(&d, &builds, registry.as_ref(), dir.path()).await;
        let Ok(BuiltOutcome::Failed(failed)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(failed.message.contains("too much memory"));
        let w = w.lock().unwrap();
        assert_eq!(w.applied.len(), 2);
        assert!(w.cluster.names(Kind::Deployment).is_empty());
    }

    #[tokio::test]
    async fn a_refusal_that_cannot_change_ends_the_release() {
        let ok = json!([{"name": "types", "state": "passed"}]);
        for (error, is_final) in [
            ("pages_changed", true),
            ("too_large", true),
            ("not_built", false),
        ] {
            let refusal = json!({"error": error, "message": "the reason"});
            let (w, builds, registry, dir) = builds(report("ready", ok.clone()), refusal).await;
            let d = importing("a1b2", 3);
            let outcome = import_build(&d, &builds, registry.as_ref(), dir.path()).await;
            match outcome {
                Ok(BuiltOutcome::Failed(f)) => {
                    assert!(is_final && f.message.starts_with("the reason"), "{error}");
                }
                Err(e) => assert!(
                    !is_final && format!("{e:#}").contains("the reason"),
                    "{e:#}"
                ),
                other => panic!("{error}: {other:?}"),
            }
            assert!(registry.pushes().is_empty());
            assert!(w.lock().unwrap().cluster.names(Kind::Deployment).is_empty());
        }
    }

    #[tokio::test]
    async fn pages_that_would_leave_their_folder_are_refused() {
        let ok = json!([{"name": "types", "state": "passed"}]);
        for bad in [
            json!({"files": [file("index.html", ""), file("../../backend/app/main.py", "other")]}),
            json!({"files": [file("other.html", "")]}),
        ] {
            let (_w, builds, registry, dir) = builds(report("ready", ok.clone()), bad).await;
            let d = importing("a1b2", 3);
            let outcome = import_build(&d, &builds, registry.as_ref(), dir.path())
                .await
                .unwrap();
            assert!(matches!(outcome, BuiltOutcome::Failed(_)));
            assert!(registry.pushes().is_empty());
        }
    }
}
