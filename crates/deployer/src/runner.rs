//! Two loops over one target, and a third for previews on dev. A pass fetches the desired list,
//! converges the cluster and reports what is observed. It runs when the API asks for something
//! else, when an image is in place, often while a change settles, and otherwise once an interval.
//! Images are imported (dev) or copied (prod) beside it, because one image can take many minutes
//! and a pause or a removal must not wait for it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_devbox_protocol::{BuiltOutcome, DesiredDeployment, ObservedReport, Target};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio::sync::{watch, Notify};

use crate::api::ApiClient;
use crate::artifacts::{
    failed, import_build, ArtifactSource, DirArtifacts, GitHubArtifacts, ImportError,
};
use crate::cluster::KubeCluster;
use crate::config::{ArtifactSettings, Settings};
use crate::converge::{ConvergeReport, Converger};
use crate::manifests::release_name;
use crate::pod_build::{remove_builds, PodBuilds};
use crate::preview::{remove_previews, Previewer};
use crate::registry::{tail, SkopeoRegistry};

const RETRY_BASE: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(15 * 60);
/// Failed attempts after which a build is reported as failed: about six hours of trying. The
/// API waits for an import as long as the review lasts, so its owner would see no reason.
const MAX_IMPORT_ATTEMPTS: u32 = 29;

/// After a change, how long passes stay close together, and how close: pods take seconds to be
/// ready, and somebody is waiting to hear that they are.
const SETTLING: Duration = Duration::from_secs(60);
const SOON: Duration = Duration::from_secs(2);
/// Seconds one request for the next change may stay open.
const CHANGE_WAIT: u64 = 20;

/// Release ID, run ID and run attempt. A digest copy has no run.
type ImageKey = (String, u64, u32);

#[derive(Default)]
pub struct ImageState {
    /// Outcomes already produced, re-posted until the API stops asking, so a lost
    /// acknowledgement never causes a second download.
    outcomes: HashMap<ImageKey, BuiltOutcome>,
    /// Failed attempts and when to try again.
    retry: HashMap<ImageKey, (u32, Instant)>,
    /// Images imported, copied or given up on. The next pass has something to do when it grows.
    moved: u64,
}

#[derive(Debug, Default)]
pub struct PassReport {
    pub failures: Vec<String>,
    pub converge: Option<ConvergeReport>,
    pub observed: Option<ObservedReport>,
    /// Of the desired list this pass converged to.
    pub cursor: Option<String>,
}

pub struct Deployer {
    pub api: ApiClient,
    pub converger: Converger,
    pub artifacts: Option<Arc<dyn ArtifactSource>>,
    pub work_dir: PathBuf,
    pub previews: Option<Arc<Previewer>>,
}

impl Deployer {
    /// Fetch desired, converge, report.
    pub async fn run_pass(&self, now: DateTime<Utc>) -> PassReport {
        let mut report = PassReport::default();
        match self.api.desired().await {
            Ok(desired) => {
                report.cursor = Some(desired.cursor);
                let converge = self.converger.converge(&desired.deployments, now).await;
                for refused in &converge.refused {
                    tracing::warn!(detail = %refused, "refused stale request");
                }
                for note in &converge.notes {
                    tracing::info!(detail = %note, "converge");
                }
                report.failures.extend(converge.errors.iter().cloned());
                report.converge = Some(converge);
            }
            // Without a parsed desired list nothing is applied and, above all, nothing is
            // deleted: an API outage must never take a running app down.
            Err(e) => report.failures.push(format!("nothing changed: {e:#}")),
        }
        // Report even when the desired fetch failed; a partial list would read as "absent",
        // so nothing is posted when the cluster cannot be listed.
        match self.converger.observe().await {
            Ok(observed) => {
                if let Err(e) = self.api.post_observed(&observed).await {
                    report.failures.push(format!("{e:#}"));
                }
                report.observed = Some(observed);
            }
            Err(e) => report.failures.push(format!("observe: {e:#}")),
        }
        for failure in &report.failures {
            tracing::error!(detail = %failure, "pass failed");
        }
        report
    }

    /// Imports or copies the images `waiting` names, one at a time. Returns what failed.
    pub async fn image_pass(
        &self,
        waiting: &[DesiredDeployment],
        state: &mut ImageState,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        let wanted: HashSet<ImageKey> = waiting.iter().map(image_key).collect();
        state.outcomes.retain(|k, _| wanted.contains(k));
        state.retry.retain(|k, _| wanted.contains(k));
        for d in waiting {
            let key = image_key(d);
            let name = release_name(&d.app_id, d.release_number);
            if !state.outcomes.contains_key(&key) {
                let (attempts, next) = *state
                    .retry
                    .entry(key.clone())
                    .or_insert((0, Instant::now()));
                if Instant::now() < next {
                    continue;
                }
                match self.move_image(d).await {
                    Ok(Some(outcome)) => {
                        state.moved += 1;
                        state.outcomes.insert(key.clone(), outcome);
                    }
                    Ok(None) => {
                        state.moved += 1;
                        tracing::info!(release = %name, "image copied");
                        continue;
                    }
                    Err(ImportError::NotReady(why)) => {
                        tracing::info!(release = %name, detail = %why, "build not ready");
                        continue;
                    }
                    Err(e) => {
                        let error = format!("{e:#}");
                        failures.push(format!("{name}: image: {error}"));
                        let attempts = attempts + 1;
                        if d.image_digest.is_none() && attempts >= MAX_IMPORT_ATTEMPTS {
                            let error = tail(&error, 300);
                            let message = format!("gave up after {attempts} attempts: {error}");
                            state.outcomes.insert(key.clone(), failed(d, message));
                        } else {
                            let delay = RETRY_BASE * 2u32.pow(attempts.min(6) - 1);
                            let next = Instant::now() + delay.min(RETRY_MAX);
                            state.retry.insert(key, (attempts, next));
                            continue;
                        }
                    }
                }
            }
            let outcome = &state.outcomes[&key];
            match outcome {
                BuiltOutcome::Imported(r) => {
                    tracing::info!(release = %name, digest = %r.image_digest, "build imported")
                }
                BuiltOutcome::Failed(f) => {
                    tracing::warn!(release = %name, message = %f.message, "build rejected")
                }
            }
            if let Err(e) = self.api.post_built(outcome).await {
                failures.push(format!("{name}: {e:#}"));
            }
        }
        for failure in &failures {
            tracing::error!(detail = %failure, "image not in place");
        }
        failures
    }

    /// Prod copies the digest from the source registry. Dev imports the build and returns
    /// what to tell the API.
    async fn move_image(&self, d: &DesiredDeployment) -> Result<Option<BuiltOutcome>, ImportError> {
        let registry = self.converger.registry.as_ref();
        if let Some(digest) = &d.image_digest {
            // The request may be older than the copy before it, which can take minutes.
            let there = registry.has_digest(&d.app_id, digest).await;
            if !there.unwrap_or(false) {
                registry.copy_by_digest(&d.app_id, digest).await?;
            }
            return Ok(None);
        }
        let source = self
            .artifacts
            .as_deref()
            .context("no --artifact-source is configured")?;
        import_build(d, source, registry, &self.work_dir)
            .await
            .map(Some)
    }

    /// Returns once the API asks for something else than at `cursor`. It waits for ever when the
    /// API cannot say: the interval still brings the next pass.
    async fn changed(&self, cursor: &str) {
        while let Ok(desired) = self.api.desired_since(cursor, CHANGE_WAIT).await {
            if desired.cursor.is_empty() {
                break;
            }
            if desired.cursor != cursor {
                return;
            }
            // Not even an API that does not wait is asked without a pause.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        std::future::pending().await
    }

    /// Removes what an earlier start left and this one does not look after. It would hold its
    /// share of the quota for ever.
    async fn remove_leftovers(&self) {
        if self.converger.cfg.target != Target::Dev {
            return;
        }
        let cluster = self.converger.cluster.as_ref();
        let mut removed = remove_builds(cluster).await;
        if self.previews.is_none() {
            removed = removed.and(remove_previews(cluster, &HashSet::new()).await);
        }
        if let Err(e) = removed {
            tracing::error!(detail = %format!("{e:#}"), "leftovers of an earlier start remain");
        }
    }

    /// Every loop, until the process stops.
    pub async fn run_loops(&self, interval: Duration) {
        self.remove_leftovers().await;
        let (waiting, mut images) = watch::channel(Vec::new());
        let in_place = Notify::new();
        let passes = async {
            let mut cursor = String::new();
            let mut settled = Instant::now();
            loop {
                let report = self.run_pass(Utc::now()).await;
                if let Some(converge) = report.converge {
                    waiting.send_replace(converge.waiting);
                }
                if let Some(now_at) = report.cursor.filter(|c| *c != cursor) {
                    cursor = now_at;
                    settled = Instant::now() + SETTLING;
                }
                let nap = match Instant::now() < settled {
                    true => interval.min(SOON),
                    false => interval,
                };
                tokio::select! {
                    () = tokio::time::sleep(nap) => {}
                    () = self.changed(&cursor) => {}
                    () = in_place.notified() => settled = Instant::now() + SETTLING,
                }
            }
        };
        let moves = async {
            let mut state = ImageState::default();
            while images.changed().await.is_ok() {
                let waiting = images.borrow_and_update().clone();
                let before = state.moved;
                self.image_pass(&waiting, &mut state).await;
                if state.moved != before {
                    in_place.notify_one();
                }
            }
        };
        let previews = async {
            if let Some(previews) = self.previews.clone() {
                previews.run().await;
            }
        };
        tokio::join!(passes, moves, previews);
    }
}

fn image_key(d: &DesiredDeployment) -> ImageKey {
    let run = d.build.as_ref().map(|b| (b.run_id, b.run_attempt));
    let (run_id, run_attempt) = run.unwrap_or_default();
    (d.release_id.clone(), run_id, run_attempt)
}

/// Creates the work directory and removes scratch left by an earlier crash.
pub fn prepare_work_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict {}", dir.display()))?;
    }
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with("import-") || name.starts_with("skopeo-"))
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {},
                _ = tokio::signal::ctrl_c() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn build_deployer(settings: Settings) -> Result<Deployer> {
    let (api_url, token_file) = (&settings.api_url, &settings.token_file);
    let api = || ApiClient::new(api_url, token_file.clone(), settings.target);
    let cluster = Arc::new(KubeCluster::try_default(&settings.namespace).await?);
    let registry = Arc::new(SkopeoRegistry::new(settings.registry));
    let artifacts: Option<Arc<dyn ArtifactSource>> = match settings.artifacts {
        None => None,
        Some(ArtifactSettings::Dir { dir, max_bytes }) => {
            Some(Arc::new(DirArtifacts::new(dir, max_bytes)))
        }
        Some(ArtifactSettings::Github {
            api_url,
            token_file,
            pipeline,
            max_bytes,
        }) => Some(Arc::new(GitHubArtifacts::new(
            &api_url, token_file, pipeline, max_bytes,
        )?)),
        Some(ArtifactSettings::Pod { runtime_images }) => Some(Arc::new(PodBuilds {
            api: api()?,
            cluster: cluster.clone(),
            registry: registry.clone(),
            cfg: settings.manifests.clone(),
            settings: settings
                .previews
                .clone()
                .context("--artifact-source pod needs --preview-image")?,
            runtime_images,
            token_file: token_file.clone(),
            work_dir: settings.work_dir.clone(),
        })),
    };
    let previews = settings.previews.map(|previews| {
        let cfg = settings.manifests.clone();
        Previewer::new(api()?, cluster.clone(), cfg, previews, token_file.clone()).map(Arc::new)
    });
    Ok(Deployer {
        api: api()?,
        previews: previews.transpose()?,
        converger: Converger {
            cluster,
            registry,
            cfg: settings.manifests,
            max_removals: settings.max_removals_per_pass,
        },
        artifacts,
        work_dir: settings.work_dir,
    })
}

/// Runs until it is told to stop, or for one converge pass with `--once`.
pub async fn run(settings: Settings) -> Result<ExitCode> {
    prepare_work_dir(&settings.work_dir)?;
    tracing::info!(
        target = settings.target.as_str(),
        namespace = %settings.namespace,
        once = settings.once,
        "deployer started"
    );
    let (once, interval) = (settings.once, Duration::from_secs(settings.interval_secs));
    let deployer = build_deployer(settings).await?;
    if once {
        let report = deployer.run_pass(Utc::now()).await;
        return Ok(ExitCode::from(u8::from(!report.failures.is_empty())));
    }
    tokio::select! {
        _ = deployer.run_loops(interval) => {}
        _ = shutdown_signal() => {}
    }
    tracing::info!("deployer stopped");
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::artifacts::tests::{
        evidence_for, image_digest, image_tar, importing, write_dir_artifact,
    };
    use crate::cluster::Kind;
    use crate::manifests::tests::{config, desired, digest};
    use crate::memory::{MemoryCluster, MemoryRegistry};
    use agent_devbox_protocol::{
        DesiredResponse, DesiredState, Envelope, ObservedAck, ObservedState, Target,
    };
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{json, Value};

    #[derive(Debug, Clone)]
    struct Seen {
        method: Method,
        path: String,
        auth: Option<String>,
        body: Value,
    }

    #[derive(Clone, Default)]
    struct Mock {
        desired: Arc<Mutex<Value>>,
        fail_desired: Arc<Mutex<Option<StatusCode>>>,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Mock {
        fn set_desired(&self, target: Target, deployments: Vec<DesiredDeployment>) {
            let body = DesiredResponse {
                target,
                cursor: format!("{deployments:?}"),
                generated_at: Utc::now(),
                deployments,
            };
            *self.desired.lock().unwrap() = serde_json::to_value(Envelope::ok(body)).unwrap();
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }

        fn clear(&self) {
            self.seen.lock().unwrap().clear();
        }
    }

    fn remember(mock: &Mock, method: Method, uri: &Uri, headers: &HeaderMap, body: &[u8]) {
        mock.seen.lock().unwrap().push(Seen {
            method,
            path: uri.path().to_string(),
            auth: headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            body: serde_json::from_slice(body).unwrap_or(Value::Null),
        });
    }

    async fn start_mock() -> (String, Mock) {
        let mock = Mock::default();
        let router = Router::new()
            .route(
                "/deployer/v1/{target}/desired",
                get(
                    |State(m): State<Mock>, uri: Uri, headers: HeaderMap| async move {
                        remember(&m, Method::GET, &uri, &headers, b"");
                        if let Some(status) = *m.fail_desired.lock().unwrap() {
                            return (status, "upstream unavailable").into_response();
                        }
                        Json(m.desired.lock().unwrap().clone()).into_response()
                    },
                ),
            )
            .route(
                "/deployer/v1/{target}/built",
                post(
                    |State(m): State<Mock>, uri: Uri, headers: HeaderMap, body: Bytes| async move {
                        remember(&m, Method::POST, &uri, &headers, &body);
                        Json(Envelope::ok(json!({"recorded": true})))
                    },
                ),
            )
            .route(
                "/deployer/v1/{target}/observed",
                post(
                    |State(m): State<Mock>, uri: Uri, headers: HeaderMap, body: Bytes| async move {
                        remember(&m, Method::POST, &uri, &headers, &body);
                        Json(Envelope::ok(ObservedAck {
                            accepted: 1,
                            stale: 0,
                        }))
                    },
                ),
            )
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}"), mock)
    }

    struct Fixture {
        mock: Mock,
        cluster: Arc<MemoryCluster>,
        registry: Arc<MemoryRegistry>,
        deployer: Deployer,
        token_file: PathBuf,
        artifact_root: tempfile::TempDir,
        _dirs: Vec<tempfile::TempDir>,
    }

    async fn fixture(target: Target) -> Fixture {
        let (base, mock) = start_mock().await;
        let secrets = tempfile::tempdir().unwrap();
        let token_file = secrets.path().join("token");
        std::fs::write(&token_file, "token-one\n").unwrap();
        let artifact_root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cluster = Arc::new(MemoryCluster::new());
        let registry = Arc::new(MemoryRegistry::new());
        let deployer = Deployer {
            api: ApiClient::new(&base, token_file.clone(), target).unwrap(),
            converger: Converger {
                cfg: config(target),
                cluster: cluster.clone(),
                registry: registry.clone(),
                max_removals: crate::converge::DEFAULT_MAX_REMOVALS_PER_PASS,
            },
            artifacts: Some(Arc::new(DirArtifacts::new(
                artifact_root.path().to_path_buf(),
                1 << 20,
            ))),
            work_dir: work.path().to_path_buf(),
            previews: None,
        };
        Fixture {
            mock,
            cluster,
            registry,
            deployer,
            token_file,
            artifact_root,
            _dirs: vec![secrets, work],
        }
    }

    #[tokio::test]
    async fn loop_imports_reports_and_follows_token_rotation() {
        let f = fixture(Target::Dev).await;
        let d = importing("abc", 1);
        write_dir_artifact(f.artifact_root.path(), &d, &evidence_for(&d, image_tar()));
        f.mock.set_desired(Target::Dev, vec![d.clone()]);

        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        let waiting = report.converge.unwrap().waiting;
        let failures = f
            .deployer
            .image_pass(&waiting, &mut ImageState::default())
            .await;
        assert!(failures.is_empty(), "{failures:?}");
        let seen = f.mock.seen();
        let paths: Vec<(Method, &str)> = seen
            .iter()
            .map(|s| (s.method.clone(), s.path.as_str()))
            .collect();
        assert_eq!(
            paths,
            vec![
                (Method::GET, "/deployer/v1/dev/desired"),
                (Method::POST, "/deployer/v1/dev/observed"),
                (Method::POST, "/deployer/v1/dev/built"),
            ]
        );
        assert!(seen
            .iter()
            .all(|s| s.auth.as_deref() == Some("Bearer token-one")));
        let expected_digest = image_digest();
        let built: BuiltOutcome = serde_json::from_value(seen[2].body.clone()).unwrap();
        match built {
            BuiltOutcome::Imported(r) => {
                assert_eq!(r.image_digest, expected_digest);
                assert_eq!(r.release_id, d.release_id);
                assert_eq!(r.evidence.run_attempt, 2);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(seen[2].body["outcome"], "imported");
        let observed: ObservedReport = serde_json::from_value(seen[1].body.clone()).unwrap();
        assert!(observed.deployments.is_empty());
        assert_eq!(f.registry.pushes(), vec!["abc:r1".to_string()]);

        // The token is rotated and the API now knows the digest.
        std::fs::write(&f.token_file, "token-two").unwrap();
        let mut served = d.clone();
        served.image_digest = Some(expected_digest.clone());
        served.build = None;
        f.mock.set_desired(Target::Dev, vec![served]);
        f.mock.clear();
        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        let seen = f.mock.seen();
        assert_eq!(seen.len(), 2, "no second import or built report");
        assert!(seen
            .iter()
            .all(|s| s.auth.as_deref() == Some("Bearer token-two")));
        let observed: ObservedReport = serde_json::from_value(seen[1].body.clone()).unwrap();
        assert_eq!(observed.deployments.len(), 1);
        let o = &observed.deployments[0];
        assert_eq!(o.state, ObservedState::Progressing);
        assert_eq!(o.image_digest.as_deref(), Some(expected_digest.as_str()));
        assert_eq!(f.registry.pushes().len(), 1);
        assert!(f.cluster.deployment("app-abc-r1").is_some());
    }

    #[tokio::test]
    async fn a_change_is_acted_on_long_before_the_interval() {
        let f = fixture(Target::Dev).await;
        let within = |what: &'static str, done: Box<dyn Fn() -> bool>| async move {
            let asked = Instant::now();
            while !done() {
                assert!(asked.elapsed() < Duration::from_secs(10), "{what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        f.mock.set_desired(Target::Dev, vec![]);
        let d = importing("abc", 1);
        write_dir_artifact(f.artifact_root.path(), &d, &evidence_for(&d, image_tar()));
        let (mock, cluster) = (f.mock.clone(), f.cluster.clone());
        let story = async {
            let m = mock.clone();
            within("a first pass", Box::new(move || !m.seen().is_empty())).await;
            mock.set_desired(Target::Dev, vec![d.clone()]);
            let m = mock.clone();
            let built = move || m.seen().iter().any(|s| s.path.ends_with("/built"));
            within("the import", Box::new(built)).await;
            let mut served = d.clone();
            served.image_digest = Some(image_digest());
            served.build = None;
            mock.set_desired(Target::Dev, vec![served]);
            let applied = move || cluster.deployment("app-abc-r1").is_some();
            within("the Deployment", Box::new(applied)).await;
        };
        tokio::select! {
            () = f.deployer.run_loops(Duration::from_secs(3600)) => unreachable!(),
            () = story => {}
        }
    }

    #[tokio::test]
    async fn a_lost_built_acknowledgement_is_reposted_without_reimporting() {
        let f = fixture(Target::Dev).await;
        let d = importing("abc", 1);
        write_dir_artifact(f.artifact_root.path(), &d, &evidence_for(&d, image_tar()));
        let mut state = ImageState::default();
        for _ in 0..2 {
            f.deployer
                .image_pass(std::slice::from_ref(&d), &mut state)
                .await;
        }
        assert_eq!(f.mock.seen().len(), 2);
        assert_eq!(f.registry.pushes().len(), 1);
        // Once the API stops asking, the outcome is forgotten.
        f.deployer.image_pass(&[], &mut state).await;
        assert!(state.outcomes.is_empty());
    }

    #[tokio::test]
    async fn an_import_that_keeps_failing_backs_off_and_is_given_up() {
        let f = fixture(Target::Dev).await;
        let d = importing("abc", 1);
        write_dir_artifact(f.artifact_root.path(), &d, &evidence_for(&d, image_tar()));
        f.registry.set_unreachable(true);
        let waiting = std::slice::from_ref(&d);
        let mut state = ImageState::default();
        assert_eq!(f.deployer.image_pass(waiting, &mut state).await.len(), 1);
        // Inside the backoff nothing is tried, and the API hears nothing yet.
        assert!(f.deployer.image_pass(waiting, &mut state).await.is_empty());
        assert!(f.mock.seen().is_empty());

        let last = (MAX_IMPORT_ATTEMPTS - 1, Instant::now());
        state.retry.insert(image_key(&d), last);
        f.deployer.image_pass(waiting, &mut state).await;
        let seen = f.mock.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].body["outcome"], "failed");
        let message = seen[0].body["message"].as_str().unwrap();
        assert!(message.contains("connection refused"), "{message}");
    }

    #[tokio::test]
    async fn slow_image_work_does_not_delay_a_pause() {
        let f = fixture(Target::Prod).await;
        f.registry.add_image("abc", &digest('a'));
        let running = desired("abc", 1, 1);
        let mut other = desired("xyz", 1, 1);
        other.host = "xyz.apps.example.com".into();
        f.mock
            .set_desired(Target::Prod, vec![running.clone(), other.clone()]);
        let transfer = f.registry.transfers.lock().await;
        let replicas = |name: &str| f.cluster.deployment(name)?.spec?.replicas;
        let until = |name: &'static str, wanted: i32| async move {
            while replicas(name) != Some(wanted) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let test = async {
            until("app-abc-r1", 1).await;
            // The copy for xyz hangs from here on.
            let mut paused = running;
            (paused.state, paused.revision) = (DesiredState::Paused, 2);
            f.mock.set_desired(Target::Prod, vec![paused, other]);
            until("app-abc-r1", 0).await;
            assert!(f.registry.copies().is_empty());
            drop(transfer);
            until("app-xyz-r1", 1).await;
        };
        tokio::select! {
            _ = f.deployer.run_loops(Duration::from_millis(5)) => {}
            done = tokio::time::timeout(Duration::from_secs(20), test) => done.unwrap(),
        }
        assert_eq!(f.registry.copies(), vec![format!("xyz@{}", digest('a'))]);
    }

    #[tokio::test]
    async fn a_failed_desired_fetch_deletes_nothing() {
        let f = fixture(Target::Dev).await;
        f.registry.add_image("abc", &digest('a'));
        f.mock.set_desired(Target::Dev, vec![desired("abc", 1, 1)]);
        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(f.cluster.names(Kind::Deployment), vec!["app-abc-r1"]);
        f.cluster.clear_writes();

        for broken in [
            Some(StatusCode::SERVICE_UNAVAILABLE),
            Some(StatusCode::UNAUTHORIZED),
            None,
        ] {
            f.mock.clear();
            match broken {
                Some(status) => *f.mock.fail_desired.lock().unwrap() = Some(status),
                None => {
                    *f.mock.fail_desired.lock().unwrap() = None;
                    *f.mock.desired.lock().unwrap() =
                        json!({"ok": true, "data": {"unexpected": 1}});
                }
            }
            let report = f.deployer.run_pass(Utc::now()).await;
            assert!(!report.failures.is_empty());
            assert!(report.converge.is_none());
            assert!(f.cluster.writes().is_empty(), "{:?}", f.cluster.writes());
            // What runs is still reported.
            let observed = f
                .mock
                .seen()
                .into_iter()
                .find(|s| s.path.ends_with("/observed"))
                .unwrap();
            assert_eq!(observed.body["deployments"].as_array().unwrap().len(), 1);
        }

        // A desired list for the other target is not trusted either.
        *f.mock.fail_desired.lock().unwrap() = None;
        f.mock.set_desired(Target::Prod, vec![]);
        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(!report.failures.is_empty());
        assert!(f.cluster.writes().is_empty());
        assert_eq!(f.cluster.names(Kind::Deployment), vec!["app-abc-r1"]);
    }

    #[tokio::test]
    async fn an_empty_answer_removes_nothing_and_mass_removals_are_spread_out() {
        let f = fixture(Target::Dev).await;
        let apps = ["a1", "a2", "a3", "a4", "a5", "a6"];
        for app in apps {
            f.registry.add_image(app, &digest('a'));
        }
        f.mock.set_desired(
            Target::Dev,
            apps.iter().map(|app| desired(app, 1, 1)).collect(),
        );
        f.deployer.run_pass(Utc::now()).await;
        f.cluster.clear_writes();

        // An empty answer, as after a database restore, is reported and removes nothing.
        f.mock.set_desired(Target::Dev, vec![]);
        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(f.cluster.writes().is_empty(), "{:?}", f.cluster.writes());
        assert_eq!(report.converge.unwrap().unlisted.len(), 6);
        assert_eq!(report.observed.unwrap().deployments.len(), 6);

        // Six explicit removals are above the default limit of five: one waits.
        let absent = |app: &&str| {
            let mut d = desired(app, 1, 2);
            d.state = DesiredState::Absent;
            d
        };
        f.mock
            .set_desired(Target::Dev, apps.iter().map(absent).collect());
        let report = f.deployer.run_pass(Utc::now()).await;
        assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
        assert_eq!(report.observed.unwrap().deployments.len(), 1);
        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(f.cluster.names(Kind::Deployment).is_empty());
    }

    #[test]
    fn stale_scratch_is_removed_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join("import-old/x")).unwrap();
        std::fs::create_dir_all(work.join("skopeo-old")).unwrap();
        std::fs::write(work.join("keep.txt"), b"x").unwrap();
        prepare_work_dir(&work).unwrap();
        let left: Vec<String> = std::fs::read_dir(&work)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["keep.txt"]);
    }
}
