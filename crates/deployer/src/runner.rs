//! One pass: fetch desired, import pending dev builds, converge, report what is observed.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_devbox_protocol::{
    BuiltOutcome, DesiredDeployment, DesiredState, ObservedReport, Target,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::api::ApiClient;
use crate::artifacts::{import_build, ArtifactSource, DirArtifacts, GitHubArtifacts, ImportError};
use crate::cluster::{Cluster, DryRunCluster, KubeCluster};
use crate::config::{ArtifactSettings, Settings};
use crate::converge::{effective_state, ConvergeReport, Converger};
use crate::manifests::{release_name, validate_desired, ManifestConfig};
use crate::memory::{MemoryCluster, MemoryRegistry};
use crate::registry::{DryRunRegistry, Registry, SkopeoRegistry};

const RETRY_BASE: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ImportKey {
    release_id: String,
    run_id: u64,
    run_attempt: u32,
}

#[derive(Default)]
struct ImportState {
    /// Outcomes already produced, re-posted until the API stops asking, so a lost
    /// acknowledgement never causes a second download.
    outcomes: HashMap<ImportKey, BuiltOutcome>,
    retry: HashMap<ImportKey, (u32, Instant)>,
}

#[derive(Debug, Default)]
pub struct PassReport {
    pub failures: Vec<String>,
    pub built: Vec<BuiltOutcome>,
    pub converge: Option<ConvergeReport>,
    pub observed: Option<ObservedReport>,
}

pub struct Deployer {
    target: Target,
    api: ApiClient,
    converger: Converger,
    artifacts: Option<Arc<dyn ArtifactSource>>,
    work_dir: PathBuf,
    dry_run: bool,
    planned: Arc<Mutex<Vec<Value>>>,
    imports: tokio::sync::Mutex<ImportState>,
}

pub struct Parts {
    pub manifests: ManifestConfig,
    pub api: ApiClient,
    pub cluster: Arc<dyn Cluster>,
    pub registry: Arc<dyn Registry>,
    pub artifacts: Option<Arc<dyn ArtifactSource>>,
    pub work_dir: PathBuf,
    pub dry_run: bool,
    /// Dry run only: there is no registry to ask, so every image is assumed present.
    pub assume_images: bool,
    pub max_removals_per_pass: usize,
}

impl Deployer {
    /// In dry-run mode the cluster and registry are wrapped so writes become planned actions.
    pub fn new(parts: Parts) -> Self {
        let planned = Arc::new(Mutex::new(Vec::new()));
        let (cluster, registry): (Arc<dyn Cluster>, Arc<dyn Registry>) = if parts.dry_run {
            let registry = DryRunRegistry::new(parts.registry, planned.clone());
            let registry = if parts.assume_images {
                registry.assuming_images()
            } else {
                registry
            };
            (
                Arc::new(DryRunCluster::new(parts.cluster, planned.clone())),
                Arc::new(registry),
            )
        } else {
            (parts.cluster, parts.registry)
        };
        Self {
            target: parts.manifests.target,
            api: parts.api,
            converger: Converger::new(parts.manifests, cluster, registry)
                .with_max_removals(parts.max_removals_per_pass),
            artifacts: parts.artifacts,
            work_dir: parts.work_dir,
            dry_run: parts.dry_run,
            planned,
            imports: tokio::sync::Mutex::new(ImportState::default()),
        }
    }

    fn record(&self, value: Value) {
        if let Ok(mut planned) = self.planned.lock() {
            planned.push(value);
        }
    }

    /// Planned actions recorded since the last call (dry-run only).
    pub fn take_planned(&self) -> Vec<Value> {
        self.planned
            .lock()
            .map(|mut p| std::mem::take(&mut *p))
            .unwrap_or_default()
    }

    pub async fn run_pass(&self, now: DateTime<Utc>) -> PassReport {
        let mut report = PassReport::default();
        let desired = match self.api.desired().await {
            Ok(d) => Some(d),
            Err(e) => {
                // Without a parsed desired list nothing is applied and, above all, nothing is
                // deleted: an API outage must never take a running app down.
                tracing::warn!(error = %format!("{e:#}"), "desired state unavailable; changing nothing");
                report.failures.push(format!("fetch desired: {e:#}"));
                None
            }
        };

        if let Some(desired) = &desired {
            if self.target == Target::Dev {
                self.import_pending(&desired.deployments, now, &mut report)
                    .await;
            }
            let converge = self.converger.converge(&desired.deployments, now).await;
            for refused in &converge.refused {
                tracing::warn!(detail = %refused, "refused stale request");
            }
            for note in &converge.notes {
                tracing::info!(detail = %note, "converge");
            }
            for error in &converge.errors {
                tracing::error!(detail = %error, "converge step failed");
            }
            report.failures.extend(converge.errors.iter().cloned());
            report.converge = Some(converge);
        }

        // Report even when the desired fetch failed; a partial list would read as "absent",
        // so nothing is posted when the cluster cannot be listed.
        match self.converger.observe().await {
            Ok(observed) => {
                if self.dry_run {
                    self.record(json!({ "action": "report_observed", "report": observed }));
                } else {
                    match self.api.post_observed(&observed).await {
                        Ok(ack) => tracing::debug!(
                            ?ack,
                            deployments = observed.deployments.len(),
                            "observed reported"
                        ),
                        Err(e) => report.failures.push(format!("report observed: {e:#}")),
                    }
                }
                report.observed = Some(observed);
            }
            Err(e) => report.failures.push(format!("observe: {e:#}")),
        }
        report
    }

    async fn import_pending(
        &self,
        desired: &[DesiredDeployment],
        now: DateTime<Utc>,
        report: &mut PassReport,
    ) {
        let pending: Vec<(&DesiredDeployment, ImportKey)> = desired
            .iter()
            .filter(|d| {
                d.image_digest.is_none()
                    && effective_state(d, now, self.target) != DesiredState::Absent
            })
            .filter(|d| validate_desired(d).is_ok())
            .filter_map(|d| {
                let build = d.build.as_ref()?;
                Some((
                    d,
                    ImportKey {
                        release_id: d.release_id.clone(),
                        run_id: build.run_id,
                        run_attempt: build.run_attempt,
                    },
                ))
            })
            .collect();
        let mut state = self.imports.lock().await;
        let wanted: HashSet<&ImportKey> = pending.iter().map(|(_, k)| k).collect();
        state.outcomes.retain(|k, _| wanted.contains(k));
        state.retry.retain(|k, _| wanted.contains(k));

        for (d, key) in pending {
            let name = release_name(&d.app_id, d.release_number);
            let outcome = if let Some(outcome) = state.outcomes.get(&key) {
                outcome.clone()
            } else if self.dry_run {
                self.record(json!({
                    "action": "import",
                    "release": name,
                    "build": d.build,
                }));
                continue;
            } else {
                if state
                    .retry
                    .get(&key)
                    .is_some_and(|(_, next)| Instant::now() < *next)
                {
                    continue;
                }
                let Some(source) = &self.artifacts else {
                    report.failures.push(format!(
                        "{name}: needs an import but no --artifact-source is configured"
                    ));
                    continue;
                };
                match import_build(
                    d,
                    source.as_ref(),
                    self.converger.registry.as_ref(),
                    &self.work_dir,
                )
                .await
                {
                    Ok(outcome) => {
                        state.retry.remove(&key);
                        state.outcomes.insert(key.clone(), outcome.clone());
                        outcome
                    }
                    Err(ImportError::NotReady(why)) => {
                        tracing::info!(release = %name, detail = %why, "build not ready");
                        continue;
                    }
                    Err(e) => {
                        let failures = state.retry.get(&key).map_or(0, |(n, _)| *n) + 1;
                        let delay = RETRY_BASE
                            .saturating_mul(2u32.saturating_pow(failures.saturating_sub(1).min(10)))
                            .min(RETRY_MAX);
                        state
                            .retry
                            .insert(key.clone(), (failures, Instant::now() + delay));
                        tracing::warn!(release = %name, error = %format!("{e:#}"), retry_in_secs = delay.as_secs(), "import failed");
                        report.failures.push(format!("{name}: import: {e:#}"));
                        continue;
                    }
                }
            };
            match &outcome {
                BuiltOutcome::Imported(r) => {
                    self.converger.record_import(&r.release_id, &r.image_digest);
                    tracing::info!(release = %name, digest = %r.image_digest, "build imported")
                }
                BuiltOutcome::Failed(f) => {
                    tracing::warn!(release = %name, message = %f.message, "build rejected")
                }
            }
            match self.api.post_built(&outcome).await {
                Ok(()) => report.built.push(outcome),
                Err(e) => report.failures.push(format!("{name}: report built: {e:#}")),
            }
        }
    }

    /// One pass; planned actions go to `out` as JSON. Returns the process exit code.
    pub async fn once(&self, out: &mut dyn Write) -> i32 {
        let report = self.run_pass(Utc::now()).await;
        self.print_planned(out);
        for failure in &report.failures {
            tracing::error!(detail = %failure, "pass failed");
        }
        i32::from(!report.failures.is_empty())
    }

    fn print_planned(&self, out: &mut dyn Write) {
        for action in self.take_planned() {
            if let Ok(text) = serde_json::to_string_pretty(&action) {
                let _ = writeln!(out, "{text}");
            }
        }
        let _ = out.flush();
    }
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

/// Builds the deployer `settings` describe. With `--dry-run-empty-cluster` it plans against
/// an empty in-memory cluster and registry and never loads a kubeconfig.
pub async fn build_deployer(settings: &Settings) -> Result<Deployer> {
    let (cluster, registry): (Arc<dyn Cluster>, Arc<dyn Registry>) =
        if settings.dry_run && settings.dry_run_empty_cluster {
            (
                Arc::new(MemoryCluster::new()),
                Arc::new(MemoryRegistry::new()),
            )
        } else {
            (
                Arc::new(KubeCluster::try_default(&settings.namespace).await?),
                Arc::new(SkopeoRegistry::new(settings.registry.clone())),
            )
        };
    let artifacts: Option<Arc<dyn ArtifactSource>> = match &settings.artifacts {
        None => None,
        Some(ArtifactSettings::Dir { dir, max_bytes }) => {
            Some(Arc::new(DirArtifacts::new(dir.clone(), *max_bytes)))
        }
        Some(ArtifactSettings::Github {
            api_url,
            token_file,
            pipeline,
            max_bytes,
        }) => Some(Arc::new(GitHubArtifacts::new(
            api_url,
            token_file.clone(),
            pipeline.clone(),
            *max_bytes,
        )?)),
    };
    let api = ApiClient::new(
        &settings.api_url,
        settings.token_file.clone(),
        settings.target,
    )?;
    Ok(Deployer::new(Parts {
        manifests: settings.manifests.clone(),
        api,
        cluster,
        registry,
        artifacts,
        work_dir: settings.work_dir.clone(),
        dry_run: settings.dry_run,
        assume_images: settings.dry_run && settings.dry_run_empty_cluster,
        max_removals_per_pass: settings.max_removals_per_pass,
    }))
}

pub async fn run(settings: Settings) -> Result<i32> {
    prepare_work_dir(&settings.work_dir)?;
    let deployer = build_deployer(&settings).await?;
    tracing::info!(
        target = settings.target.as_str(),
        namespace = %settings.namespace,
        dry_run = settings.dry_run,
        empty_cluster = settings.dry_run_empty_cluster,
        once = settings.once,
        "deployer started"
    );

    if settings.once {
        return Ok(deployer.once(&mut std::io::stdout()).await);
    }
    let interval = Duration::from_secs(settings.interval_secs);
    loop {
        tokio::select! {
            report = deployer.run_pass(Utc::now()) => {
                deployer.print_planned(&mut std::io::stdout());
                if !report.failures.is_empty() {
                    tracing::warn!(failures = report.failures.len(), "pass finished with failures");
                }
            }
            _ = shutdown_signal() => break,
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown_signal() => break,
        }
    }
    tracing::info!("deployer stopped");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::tests::{
        evidence_for, image_digest, image_tar, importing, write_dir_artifact,
    };
    use crate::cluster::Kind;
    use crate::manifests::tests::{config, desired, digest};
    use crate::memory::{MemoryCluster, MemoryRegistry};
    use agent_devbox_protocol::{DesiredResponse, Envelope, ObservedAck, ObservedState};
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};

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

    async fn fixture(target: Target, dry_run: bool) -> Fixture {
        let (base, mock) = start_mock().await;
        let secrets = tempfile::tempdir().unwrap();
        let token_file = secrets.path().join("token");
        std::fs::write(&token_file, "token-one\n").unwrap();
        let artifact_root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cluster = Arc::new(MemoryCluster::new());
        let registry = Arc::new(MemoryRegistry::new());
        let deployer = Deployer::new(Parts {
            manifests: config(target),
            api: ApiClient::new(&base, token_file.clone(), target).unwrap(),
            cluster: cluster.clone(),
            registry: registry.clone(),
            artifacts: Some(Arc::new(DirArtifacts::new(
                artifact_root.path().to_path_buf(),
                1 << 20,
            ))),
            work_dir: work.path().to_path_buf(),
            dry_run,
            assume_images: false,
            max_removals_per_pass: crate::converge::DEFAULT_MAX_REMOVALS_PER_PASS,
        });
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
        let f = fixture(Target::Dev, false).await;
        let d = importing("abc", 1);
        write_dir_artifact(f.artifact_root.path(), &d, &evidence_for(&d, image_tar()));
        f.mock.set_desired(Target::Dev, vec![d.clone()]);

        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        let seen = f.mock.seen();
        let paths: Vec<(Method, &str)> = seen
            .iter()
            .map(|s| (s.method.clone(), s.path.as_str()))
            .collect();
        assert_eq!(
            paths,
            vec![
                (Method::GET, "/deployer/v1/dev/desired"),
                (Method::POST, "/deployer/v1/dev/built"),
                (Method::POST, "/deployer/v1/dev/observed"),
            ]
        );
        assert!(seen
            .iter()
            .all(|s| s.auth.as_deref() == Some("Bearer token-one")));
        let expected_digest = image_digest().to_string();
        let built: BuiltOutcome = serde_json::from_value(seen[1].body.clone()).unwrap();
        match built {
            BuiltOutcome::Imported(r) => {
                assert_eq!(r.image_digest, expected_digest);
                assert_eq!(r.release_id, d.release_id);
                assert_eq!(r.evidence.run_attempt, 2);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(seen[1].body["outcome"], "imported");
        let observed: ObservedReport = serde_json::from_value(seen[2].body.clone()).unwrap();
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
    async fn a_lost_built_acknowledgement_is_reposted_without_reimporting() {
        let f = fixture(Target::Dev, false).await;
        let d = importing("abc", 1);
        write_dir_artifact(f.artifact_root.path(), &d, &evidence_for(&d, image_tar()));
        f.mock.set_desired(Target::Dev, vec![d.clone()]);
        f.deployer.run_pass(Utc::now()).await;
        f.deployer.run_pass(Utc::now()).await;
        let built = f
            .mock
            .seen()
            .iter()
            .filter(|s| s.path.ends_with("/built"))
            .count();
        assert_eq!(built, 2);
        assert_eq!(f.registry.pushes().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_desired_fetch_deletes_nothing() {
        let f = fixture(Target::Dev, false).await;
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
    async fn dry_run_once_prints_manifests_and_writes_nothing() {
        let f = fixture(Target::Prod, true).await;
        f.registry.add_source_image("abc", &digest('a'));
        let mut d = desired("abc", 1, 1);
        d.host = "abc.apps.example.com".into();
        f.mock.set_desired(Target::Prod, vec![d]);

        let mut out = Vec::new();
        let code = f.deployer.once(&mut out).await;
        assert_eq!(code, 0);
        assert!(f.cluster.writes().is_empty());
        assert!(f.registry.copies().is_empty());
        let seen = f.mock.seen();
        assert_eq!(seen.len(), 1, "only the desired fetch reaches the API");

        let text = String::from_utf8(out).unwrap();
        let actions: Vec<Value> = serde_json::Deserializer::from_str(&text)
            .into_iter::<Value>()
            .map(Result::unwrap)
            .collect();
        let kinds: Vec<(&str, &str)> = actions
            .iter()
            .filter(|a| a["action"] == "apply")
            .map(|a| (a["kind"].as_str().unwrap(), a["name"].as_str().unwrap()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("NetworkPolicy", "app-abc-r1"),
                ("Service", "app-abc-r1"),
                ("Deployment", "app-abc-r1"),
                ("Ingress", "app-abc-adb"),
                ("Ingress", "app-abc"),
            ]
        );
        let deployment = actions.iter().find(|a| a["kind"] == "Deployment").unwrap();
        assert_eq!(deployment["manifest"]["kind"], "Deployment");
        assert_eq!(
            deployment["manifest"]["spec"]["template"]["spec"]["automountServiceAccountToken"],
            false
        );
        assert!(actions.iter().any(|a| a["action"] == "copy_image"));
        assert!(actions.iter().any(|a| a["action"] == "report_observed"));
    }

    #[tokio::test]
    async fn dry_run_plans_imports_without_downloading() {
        let f = fixture(Target::Dev, true).await;
        let d = importing("abc", 1);
        write_dir_artifact(f.artifact_root.path(), &d, &evidence_for(&d, image_tar()));
        f.mock.set_desired(Target::Dev, vec![d]);
        let mut out = Vec::new();
        assert_eq!(f.deployer.once(&mut out).await, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\"action\": \"import\""), "{text}");
        assert!(f.registry.pushes().is_empty());
        assert_eq!(f.mock.seen().len(), 1);
    }

    #[tokio::test]
    async fn an_empty_answer_removes_nothing_and_mass_removals_fail_the_pass() {
        let f = fixture(Target::Dev, false).await;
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

        // Six explicit removals are above the default limit of five: nothing goes.
        let absent = |app: &&str| {
            let mut d = desired(app, 1, 2);
            d.state = DesiredState::Absent;
            d
        };
        f.mock
            .set_desired(Target::Dev, apps.iter().map(absent).collect());
        f.mock.clear();
        let mut out = Vec::new();
        assert_eq!(f.deployer.once(&mut out).await, 1);
        assert!(f.cluster.writes().is_empty(), "{:?}", f.cluster.writes());
        let observed = f
            .mock
            .seen()
            .into_iter()
            .find(|s| s.path.ends_with("/observed"))
            .unwrap();
        assert_eq!(observed.body["deployments"].as_array().unwrap().len(), 6);

        // Five are within it.
        f.mock
            .set_desired(Target::Dev, apps[..5].iter().map(absent).collect());
        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(f.cluster.names(Kind::Deployment), vec!["app-a6-r1"]);
    }

    #[tokio::test]
    async fn a_desired_digest_other_than_the_imported_one_is_refused() {
        let f = fixture(Target::Dev, false).await;
        let d = importing("abc", 1);
        write_dir_artifact(f.artifact_root.path(), &d, &evidence_for(&d, image_tar()));
        f.mock.set_desired(Target::Dev, vec![d.clone()]);
        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);

        // The API answers with another image that happens to be in the registry.
        f.registry.add_image("abc", &digest('b'));
        let mut swapped = d.clone();
        swapped.image_digest = Some(digest('b'));
        swapped.build = None;
        f.mock.set_desired(Target::Dev, vec![swapped]);
        let report = f.deployer.run_pass(Utc::now()).await;
        assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
        assert!(report.failures[0].contains("imported"));
        assert!(f.cluster.deployment("app-abc-r1").is_none());

        let mut genuine = d.clone();
        genuine.image_digest = Some(image_digest().to_string());
        genuine.build = None;
        f.mock.set_desired(Target::Dev, vec![genuine]);
        let report = f.deployer.run_pass(Utc::now()).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(f.cluster.deployment("app-abc-r1").is_some());
    }

    #[tokio::test]
    async fn an_empty_cluster_dry_run_needs_no_cluster_or_registry() {
        let (base, mock) = start_mock().await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "token-one").unwrap();
        let artifacts = dir.path().join("artifacts");
        std::fs::create_dir(&artifacts).unwrap();
        let pending = importing("abc", 1);
        write_dir_artifact(&artifacts, &pending, &evidence_for(&pending, image_tar()));
        mock.set_desired(Target::Dev, vec![pending, desired("xyz", 1, 1)]);

        // `--work-dir` refuses /tmp, where test temporary directories usually live.
        let work_root = tempfile::tempdir_in("/var/tmp").unwrap();
        let work = work_root.path().join("work");
        let argv: Vec<String> = [
            "agent-devbox-deployer",
            "--target",
            "dev",
            "--api-url",
            &base,
            "--token-file",
            token.to_str().unwrap(),
            "--namespace",
            "adb-apps-dev",
            "--registry",
            "registry.example.com/apps",
            "--gateway-namespace",
            "traefik",
            "--gateway-pod-label",
            "app.kubernetes.io/name=traefik",
            "--auth-service-name",
            "adb-api",
            "--apps-domain",
            "apps.example.com",
            "--artifact-source",
            "dir",
            "--artifact-dir",
            artifacts.to_str().unwrap(),
            "--work-dir",
            work.to_str().unwrap(),
            "--once",
            "--dry-run",
            "--dry-run-empty-cluster",
        ]
        .iter()
        .map(|a| a.to_string())
        .collect();
        let settings = <crate::config::Args as clap::Parser>::try_parse_from(argv)
            .unwrap()
            .into_settings()
            .unwrap();
        let deployer = build_deployer(&settings).await.unwrap();
        let mut out = Vec::new();
        assert_eq!(deployer.once(&mut out).await, 0);
        let text = String::from_utf8(out).unwrap();
        let actions: Vec<Value> = serde_json::Deserializer::from_str(&text)
            .into_iter::<Value>()
            .map(Result::unwrap)
            .collect();
        let applied: Vec<&str> = actions
            .iter()
            .filter(|a| a["action"] == "apply")
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            applied,
            vec![
                "app-xyz-r1",
                "app-xyz-r1",
                "app-xyz-r1",
                "app-xyz-r1-adb",
                "app-xyz-r1"
            ]
        );
        assert!(actions.iter().any(|a| a["action"] == "import"));
        assert!(actions.iter().any(|a| a["action"] == "assume_image"));
        assert!(actions.iter().any(|a| a["action"] == "report_observed"));
        // Only the desired list was fetched: nothing was posted.
        assert_eq!(mock.seen().len(), 1);
    }

    #[tokio::test]
    async fn once_exits_non_zero_when_a_step_fails() {
        let f = fixture(Target::Dev, false).await;
        *f.mock.fail_desired.lock().unwrap() = Some(StatusCode::BAD_GATEWAY);
        let mut out = Vec::new();
        assert_eq!(f.deployer.once(&mut out).await, 1);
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
