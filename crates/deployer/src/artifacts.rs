//! Import of a build artifact into the dev registry.
//!
//! The build job has no publish credentials, so the dev deployer fetches its artifact
//! (`image.tar`, an OCI archive, and `evidence.json`), checks where the run came from, the
//! evidence against the desired record and the archive's SHA-256, and only then pushes that
//! archive with `skopeo`, which verifies every blob and returns the digest it stored.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_devbox_protocol::{
    BuildEvidence, BuildFailedReport, BuildRef, BuiltOutcome, BuiltReport, DesiredDeployment,
};
use anyhow::{anyhow, bail, Context};
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, USER_AGENT};
use reqwest::{Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::manifests::{is_image_digest, is_release_id};
use crate::registry::{tail, Registry};

pub const IMAGE_TAR: &str = "image.tar";
pub const EVIDENCE_JSON: &str = "evidence.json";
const STATUS_JSON: &str = "status.json";
const MAX_EVIDENCE_BYTES: u64 = 1024 * 1024;
const MAX_API_BYTES: usize = 4 * 1024 * 1024;
const MAX_ZIP_DIRECTORY_BYTES: u32 = 64 * 1024;
pub const DEFAULT_PIPELINE_WORKFLOW: &str = ".github/workflows/app-release.yml";
pub const DEFAULT_PIPELINE_REF: &str = "main";

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The build has not finished. Try again on a later pass; report nothing.
    #[error("build not ready: {0}")]
    NotReady(String),
    /// The artifact or its evidence is unacceptable. Reported as `BuiltOutcome::Failed`.
    #[error("{0}")]
    Rejected(String),
    /// Network, registry or disk trouble. Retried with backoff.
    #[error(transparent)]
    Transient(#[from] anyhow::Error),
}

fn rejected(why: impl Into<String>) -> ImportError {
    ImportError::Rejected(why.into())
}

/// Rejects the build unless `what` is exactly what the release expects.
fn expect(what: &str, found: impl ToString, expected: impl ToString) -> Result<(), ImportError> {
    let (found, expected) = (found.to_string(), expected.to_string());
    if found == expected {
        return Ok(());
    }
    Err(rejected(format!(
        "{what} is {} but the release expects {}",
        shown(&found),
        shown(&expected)
    )))
}

#[derive(Debug, Clone)]
pub struct Fetched {
    pub image_tar: PathBuf,
    pub evidence_json: PathBuf,
    /// The pipeline commit the run built from, when the source knows the run. The
    /// evidence must name the same commit.
    pub pipeline_commit: Option<String>,
}

#[async_trait]
pub trait ArtifactSource: Send + Sync {
    /// Makes `image.tar` and `evidence.json` of `build` available. `scratch` is an empty
    /// directory that the caller deletes afterwards.
    async fn fetch(
        &self,
        desired: &DesiredDeployment,
        build: &BuildRef,
        scratch: &Path,
    ) -> Result<Fetched, ImportError>;
}

/// Quoted, single-line and bounded, for messages that echo untrusted values.
fn shown(raw: &str) -> String {
    let short: String = raw.chars().take(80).collect();
    format!("{short:?}")
}

// ---------------------------------------------------------------------------
// GitHub Actions artifacts
// ---------------------------------------------------------------------------

/// The only workflow whose runs may be imported: repository, workflow file and branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pipeline {
    /// `owner/name`.
    pub repo: String,
    /// Workflow path in that repository, such as `.github/workflows/app-release.yml`.
    pub workflow: String,
    /// Branch the run must have been dispatched on.
    pub git_ref: String,
}

pub struct GitHubArtifacts {
    http: reqwest::Client,
    api: Url,
    token_file: PathBuf,
    pipeline: Pipeline,
    max_bytes: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RunInfo {
    status: Option<String>,
    conclusion: Option<String>,
    run_attempt: u32,
    path: Option<String>,
    event: Option<String>,
    head_branch: Option<String>,
    head_sha: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ArtifactList {
    artifacts: Vec<ArtifactInfo>,
}

#[derive(Debug, Deserialize)]
struct ArtifactInfo {
    id: u64,
    name: String,
    expired: bool,
}

impl GitHubArtifacts {
    pub fn new(
        api_url: &str,
        token_file: PathBuf,
        pipeline: Pipeline,
        max_bytes: u64,
    ) -> anyhow::Result<Self> {
        let api = Url::parse(&format!("{}/", api_url.trim_end_matches('/')))
            .context("--github-api-url")?;
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static("agent-devbox-deployer"),
        );
        headers.insert(
            "X-GitHub-Api-Version",
            HeaderValue::from_static("2022-11-28"),
        );
        // A download redirects to blob storage; reqwest drops the token on another origin.
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            http,
            api,
            token_file,
            pipeline,
            max_bytes,
        })
    }

    /// GET below the pipeline repository. Every failure is retried, a 404 too: GitHub answers
    /// that while a token lacks access or a new run is not visible yet.
    async fn get(&self, path: &str, token: &str) -> anyhow::Result<Response> {
        let path = format!("repos/{}/{path}", self.pipeline.repo);
        let resp = self
            .http
            .get(self.api.join(&path)?)
            .bearer_auth(token)
            .header(ACCEPT, "application/vnd.github+json")
            .send()
            .await
            // Blob storage URLs carry a signature, which the error would print.
            .map_err(|e| anyhow!("GitHub request {path}: {}", e.without_url()))?;
        if !matches!(resp.status(), StatusCode::OK | StatusCode::GONE) {
            bail!("GitHub {path} answered {}", resp.status());
        }
        Ok(resp)
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str, token: &str) -> anyhow::Result<T> {
        let resp = self.get(path, token).await?;
        let bytes = crate::api::read_bounded(resp, MAX_API_BYTES).await?;
        serde_json::from_slice(&bytes).with_context(|| format!("GitHub {path}: unexpected JSON"))
    }

    async fn download(&self, id: u64, token: &str, dest: &Path) -> Result<(), ImportError> {
        let path = format!("actions/artifacts/{id}/zip");
        let mut resp = self.get(&path, token).await?;
        if resp.status() == StatusCode::GONE {
            return Err(rejected("the build artifact has expired"));
        }
        let mut file = tokio::fs::File::create(dest)
            .await
            .context("create artifact download file")?;
        let mut written: u64 = 0;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| anyhow!("artifact download: {}", e.without_url()))?
        {
            written += chunk.len() as u64;
            if written > self.max_bytes {
                return Err(rejected(format!(
                    "the build artifact is above the {} byte limit",
                    self.max_bytes
                )));
            }
            file.write_all(&chunk)
                .await
                .context("write artifact download")?;
        }
        file.flush().await.context("write artifact download")?;
        Ok(())
    }
}

#[async_trait]
impl ArtifactSource for GitHubArtifacts {
    async fn fetch(
        &self,
        _desired: &DesiredDeployment,
        build: &BuildRef,
        scratch: &Path,
    ) -> Result<Fetched, ImportError> {
        let token = crate::api::read_token(&self.token_file)
            .await
            .context("--github-token-file")?;
        let run_path = format!("actions/runs/{}", build.run_id);
        let run: RunInfo = self.get_json(&run_path, &token).await?;
        let status = run.status.unwrap_or_default();
        if status != "completed" {
            let (id, status) = (build.run_id, shown(&status));
            return Err(ImportError::NotReady(format!("run {id} is {status}")));
        }
        // Only the release workflow, dispatched by the API on the pipeline branch, builds
        // images: a run of another workflow or from a pull request may not be imported.
        let path = run.path.unwrap_or_default();
        let workflow = path.split('@').next().unwrap_or_default();
        let pipeline = &self.pipeline;
        for (what, found, expected) in [
            ("run conclusion", run.conclusion, "success"),
            ("run workflow", Some(workflow.into()), &pipeline.workflow),
            ("run event", run.event, "workflow_dispatch"),
            ("run branch", run.head_branch, &pipeline.git_ref),
        ] {
            expect(what, found.unwrap_or_default(), expected)?;
        }
        expect("run attempt", run.run_attempt, build.run_attempt)?;
        let head_sha = run
            .head_sha
            .ok_or_else(|| rejected("run has no head commit"))?;

        let list: ArtifactList = self
            .get_json(&format!("{run_path}/artifacts?per_page=100"), &token)
            .await?;
        // A re-run can upload the same name again; the newest belongs to the latest attempt,
        // and the evidence check pins the attempt either way.
        let artifact = list
            .artifacts
            .into_iter()
            .filter(|a| a.name == build.artifact_name)
            .max_by_key(|a| a.id)
            .ok_or_else(|| {
                let name = shown(&build.artifact_name);
                rejected(format!("run {} has no artifact named {name}", build.run_id))
            })?;
        if artifact.expired {
            return Err(rejected("the build artifact has expired"));
        }

        let zip_path = scratch.join("artifact.zip");
        self.download(artifact.id, &token, &zip_path).await?;
        let (dest, max) = (scratch.to_path_buf(), self.max_bytes);
        let fetched = tokio::task::spawn_blocking(move || {
            let result = extract_artifact(&zip_path, &dest, max);
            // The zip is as large as the image; free the space before the push.
            let _ = std::fs::remove_file(&zip_path);
            result
        })
        .await
        .map_err(|e| anyhow!("unpack task: {e}"))??;
        Ok(Fetched {
            pipeline_commit: Some(head_sha),
            ..fetched
        })
    }
}

/// Refuses, before the zip reader builds its index, an archive that lists more than the two
/// files or a large directory. The end record must be the last thing in the file, so the
/// reader finds this one. Two files under the size cap never need zip64.
fn check_zip_directory(file: &mut File) -> Result<(), ImportError> {
    // The end record, and the 20 bytes before it that would hold a zip64 locator.
    let mut tail = [0u8; 42];
    file.seek(SeekFrom::End(-42))
        .and_then(|_| file.read_exact(&mut tail))
        .map_err(|_| rejected("artifact is not a valid zip"))?;
    let (before, end) = tail.split_at(20);
    let directory_bytes = u32::from_le_bytes([end[12], end[13], end[14], end[15]]);
    if !end.starts_with(b"PK\x05\x06")
        || before.starts_with(b"PK\x06\x07")
        || end[8..12] != [2, 0, 2, 0]
        || directory_bytes > MAX_ZIP_DIRECTORY_BYTES
    {
        return Err(rejected(
            "artifact is not a plain zip of exactly image.tar and evidence.json",
        ));
    }
    Ok(())
}

/// Unpacks exactly `image.tar` and `evidence.json` from a workflow artifact zip. Nothing is
/// written under a name taken from the zip.
pub fn extract_artifact(
    zip_path: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<Fetched, ImportError> {
    let mut file = File::open(zip_path).context("open artifact zip")?;
    check_zip_directory(&mut file)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| rejected(format!("artifact is not a valid zip: {e}")))?;
    for (name, limit) in [(IMAGE_TAR, max_bytes), (EVIDENCE_JSON, MAX_EVIDENCE_BYTES)] {
        let entry = archive
            .by_name(name)
            .map_err(|e| rejected(format!("artifact entry {name}: {e}")))?;
        let mut out =
            File::create_new(dest.join(name)).with_context(|| format!("create {name}"))?;
        // The stream is capped, because the size the zip declares may be wrong.
        let copied = std::io::copy(&mut entry.take(limit + 1), &mut out)
            .with_context(|| format!("unpack {name}"))?;
        if copied > limit {
            return Err(rejected(format!("{name} is larger than {limit} bytes")));
        }
    }
    Ok(Fetched {
        image_tar: dest.join(IMAGE_TAR),
        evidence_json: dest.join(EVIDENCE_JSON),
        pipeline_commit: None,
    })
}

// ---------------------------------------------------------------------------
// Local directory (home lab)
// ---------------------------------------------------------------------------

/// `<dir>/<release_id>/{image.tar,evidence.json,status.json}` written by a local build script.
pub struct DirArtifacts {
    dir: PathBuf,
    max_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct LocalStatus {
    state: String,
    #[serde(default)]
    message: Option<String>,
}

impl DirArtifacts {
    pub fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self { dir, max_bytes }
    }
}

fn regular_file(path: &Path, max: u64) -> Result<(), ImportError> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= max => Ok(()),
        Ok(_) => Err(rejected(format!(
            "{name} is not a regular file of at most {max} bytes"
        ))),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(rejected(format!(
            "the build succeeded but {name} is missing"
        ))),
        Err(e) => Err(anyhow!("stat {}: {e}", path.display()).into()),
    }
}

#[async_trait]
impl ArtifactSource for DirArtifacts {
    async fn fetch(
        &self,
        _desired: &DesiredDeployment,
        build: &BuildRef,
        _scratch: &Path,
    ) -> Result<Fetched, ImportError> {
        if !is_release_id(&build.release_id) {
            return Err(rejected("release_id cannot name an artifact directory"));
        }
        let base = self.dir.join(&build.release_id);
        let status_path = base.join(STATUS_JSON);
        let raw = match tokio::fs::read(&status_path).await {
            Ok(raw) => raw,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(ImportError::NotReady("no local build status yet".into()))
            }
            Err(e) => return Err(anyhow!("read {}: {e}", status_path.display()).into()),
        };
        let status: LocalStatus = serde_json::from_slice(&raw)
            .map_err(|e| rejected(format!("status.json is not valid: {e}")))?;
        match status.state.as_str() {
            "succeeded" => {}
            "failed" => {
                return Err(rejected(format!(
                    "local build failed: {}",
                    tail(status.message.as_deref().unwrap_or("no message"), 200)
                )))
            }
            other => {
                return Err(ImportError::NotReady(format!(
                    "local build is {}",
                    shown(other)
                )))
            }
        }
        let fetched = Fetched {
            image_tar: base.join(IMAGE_TAR),
            evidence_json: base.join(EVIDENCE_JSON),
            pipeline_commit: None,
        };
        regular_file(&fetched.image_tar, self.max_bytes)?;
        regular_file(&fetched.evidence_json, MAX_EVIDENCE_BYTES)?;
        Ok(fetched)
    }
}

// ---------------------------------------------------------------------------
// Verification and push
// ---------------------------------------------------------------------------

/// Compares every bound field of the evidence with the desired record, its build and, when
/// the source knows the run, the commit the run built from.
fn verify_evidence(
    desired: &DesiredDeployment,
    build: &BuildRef,
    evidence: &BuildEvidence,
    pipeline_commit: Option<&str>,
) -> Result<(), ImportError> {
    let e = evidence;
    expect("evidence app_id", &e.app_id, &desired.app_id)?;
    expect("evidence release_id", &e.release_id, &desired.release_id)?;
    expect("evidence repo_id", e.repo_id, desired.repo_id)?;
    expect(
        "evidence source_commit",
        &e.source_commit,
        &desired.source_commit,
    )?;
    expect("evidence run_id", e.run_id, build.run_id)?;
    expect("evidence run_attempt", e.run_attempt, build.run_attempt)?;
    if let Some(commit) = pipeline_commit {
        expect("evidence pipeline_commit", &e.pipeline_commit, commit)?;
    }
    if e.checks.is_empty() {
        return Err(rejected("evidence lists no build checks"));
    }
    if let Some(check) = e.checks.iter().find(|c| !c.passed) {
        return Err(rejected(format!(
            "build check {} failed",
            shown(&check.name)
        )));
    }
    Ok(())
}

/// Skopeo unpacks a compressed archive too, however large it grows, so only a plain tar
/// passes: its size is the one that was checked.
fn is_plain_tar(path: &Path) -> std::io::Result<bool> {
    let mut head = Vec::new();
    File::open(path)?.take(262).read_to_end(&mut head)?;
    Ok(head.get(257..) == Some(b"ustar"))
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn failed(desired: &DesiredDeployment, message: String) -> BuiltOutcome {
    BuiltOutcome::Failed(BuildFailedReport {
        app_id: desired.app_id.clone(),
        release_id: desired.release_id.clone(),
        message,
    })
}

/// Fetches, verifies and pushes one build. A rejected artifact is reported as
/// `BuiltOutcome::Failed` and nothing is pushed; `NotReady` and `Transient` are retried.
pub async fn import_build(
    desired: &DesiredDeployment,
    source: &dyn ArtifactSource,
    registry: &dyn Registry,
    work_dir: &Path,
) -> Result<BuiltOutcome, ImportError> {
    match verify_and_push(desired, source, registry, work_dir).await {
        Ok(report) => Ok(BuiltOutcome::Imported(report)),
        Err(ImportError::Rejected(message)) => Ok(failed(desired, message)),
        Err(e) => Err(e),
    }
}

async fn verify_and_push(
    desired: &DesiredDeployment,
    source: &dyn ArtifactSource,
    registry: &dyn Registry,
    work_dir: &Path,
) -> Result<BuiltReport, ImportError> {
    let build = desired
        .build
        .as_ref()
        .context("release has no build to import")?;
    expect("build release_id", &build.release_id, &desired.release_id)?;
    let scratch = tempfile::Builder::new()
        .prefix("import-")
        .tempdir_in(work_dir)
        .context("create import scratch directory")?;
    let fetched = source.fetch(desired, build, scratch.path()).await?;

    let raw = std::fs::read(&fetched.evidence_json).context("read evidence.json")?;
    let evidence: BuildEvidence = serde_json::from_slice(&raw)
        .map_err(|e| rejected(format!("evidence.json is not valid: {e}")))?;
    let commit = fetched.pipeline_commit.as_deref();
    verify_evidence(desired, build, &evidence, commit)?;

    let image = fetched.image_tar.clone();
    let (sha256, plain) = tokio::task::spawn_blocking(move || {
        std::io::Result::Ok((sha256_file(&image)?, is_plain_tar(&image)?))
    })
    .await
    .map_err(|e| anyhow!("hash task: {e}"))?
    .context("read image.tar")?;
    expect(
        "evidence image_tar_sha256",
        &evidence.image_tar_sha256,
        sha256,
    )?;
    if !plain {
        return Err(rejected("image.tar is not an uncompressed tar"));
    }

    // The evidence names this very file, and the digest is the one the registry stored for
    // it: that is what binds the image to the checked run.
    let image_digest = registry
        .import_archive(&fetched.image_tar, &desired.app_id, desired.release_number)
        .await?;
    if !is_image_digest(&image_digest) {
        return Err(anyhow!("registry returned an invalid digest").into());
    }
    Ok(BuiltReport {
        app_id: desired.app_id.clone(),
        release_id: desired.release_id.clone(),
        image_digest,
        evidence,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::manifests::tests::desired;
    use crate::memory::MemoryRegistry;
    use agent_devbox_protocol::CheckResult;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use zip::write::SimpleFileOptions;

    /// What passes for an OCI archive here: only `skopeo` looks inside one.
    pub(crate) fn image_tar() -> &'static [u8] {
        static TAR: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        TAR.get_or_init(|| {
            let mut tar = vec![0u8; 1024];
            tar[257..262].copy_from_slice(b"ustar");
            tar
        })
    }

    /// The digest `MemoryRegistry` stores [`image_tar`] under.
    pub(crate) fn image_digest() -> String {
        format!("sha256:{}", hex::encode(Sha256::digest(image_tar())))
    }

    pub(crate) fn pipeline() -> Pipeline {
        Pipeline {
            repo: "contoso/platform".into(),
            workflow: DEFAULT_PIPELINE_WORKFLOW.into(),
            git_ref: DEFAULT_PIPELINE_REF.into(),
        }
    }

    pub(crate) fn build_ref(release_id: &str) -> BuildRef {
        BuildRef {
            release_id: release_id.into(),
            run_id: 9001,
            run_attempt: 2,
            artifact_name: format!("build-{release_id}"),
        }
    }

    pub(crate) fn importing(app: &str, release: u32) -> DesiredDeployment {
        let mut d = desired(app, release, 1);
        d.image_digest = None;
        d.build = Some(build_ref(&d.release_id));
        d
    }

    pub(crate) fn evidence_for(d: &DesiredDeployment, image: &[u8]) -> BuildEvidence {
        let build = d.build.as_ref().unwrap();
        BuildEvidence {
            app_id: d.app_id.clone(),
            release_id: d.release_id.clone(),
            repo_id: d.repo_id,
            source_commit: d.source_commit.clone(),
            recipe_version: "recipe@1".into(),
            pipeline_commit: "f".repeat(40),
            run_id: build.run_id,
            run_attempt: build.run_attempt,
            image_tar_sha256: hex::encode(Sha256::digest(image)),
            checks: vec![CheckResult {
                name: "tests".into(),
                passed: true,
                detail: String::new(),
            }],
        }
    }

    pub(crate) fn write_dir_artifact(root: &Path, d: &DesiredDeployment, evidence: &BuildEvidence) {
        let base = root.join(&d.release_id);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join(IMAGE_TAR), image_tar()).unwrap();
        std::fs::write(
            base.join(EVIDENCE_JSON),
            serde_json::to_vec(evidence).unwrap(),
        )
        .unwrap();
        std::fs::write(base.join(STATUS_JSON), br#"{"state":"succeeded"}"#).unwrap();
    }

    pub(crate) fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut cursor);
            for (name, data) in entries {
                w.start_file(*name, SimpleFileOptions::default()).unwrap();
                w.write_all(data).unwrap();
            }
            w.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn expect_failed(outcome: &BuiltOutcome, needle: &str) {
        match outcome {
            BuiltOutcome::Failed(f) => assert!(
                f.message.contains(needle),
                "message {:?} should mention {needle}",
                f.message
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dir_import_pushes_after_verification() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let d = importing("abc", 1);
        write_dir_artifact(root.path(), &d, &evidence_for(&d, image_tar()));
        let registry = MemoryRegistry::new();
        let source = DirArtifacts::new(root.path().to_path_buf(), 1 << 20);
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        let expected = image_digest();
        match outcome {
            BuiltOutcome::Imported(r) => {
                assert_eq!(r.image_digest, expected);
                assert_eq!(r.app_id, "abc");
                assert_eq!(r.release_id, d.release_id);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(registry.pushes(), vec!["abc:r1".to_string()]);
        // Scratch space is removed after each import.
        assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn every_evidence_mismatch_fails_without_pushing() {
        let d = importing("abc", 1);
        type Mutation = fn(&mut BuildEvidence);
        let cases: Vec<(&str, Mutation)> = vec![
            ("app_id", |e| e.app_id = "other".into()),
            ("release_id", |e| e.release_id = "rel-other".into()),
            ("repo_id", |e| e.repo_id += 1),
            ("source_commit", |e| e.source_commit = "deadbeef".into()),
            ("run_id", |e| e.run_id += 1),
            ("run_attempt", |e| e.run_attempt += 1),
            ("image_tar_sha256", |e| e.image_tar_sha256 = "0".repeat(64)),
            ("no build checks", |e| e.checks.clear()),
            ("build check", |e| {
                e.checks.push(CheckResult {
                    name: "typecheck".into(),
                    passed: false,
                    detail: "2 errors".into(),
                })
            }),
        ];
        for (field, mutate) in cases {
            let root = tempfile::tempdir().unwrap();
            let work = tempfile::tempdir().unwrap();
            let mut evidence = evidence_for(&d, image_tar());
            mutate(&mut evidence);
            write_dir_artifact(root.path(), &d, &evidence);
            let registry = MemoryRegistry::new();
            let source = DirArtifacts::new(root.path().to_path_buf(), 1 << 20);
            let outcome = import_build(&d, &source, &registry, work.path())
                .await
                .unwrap();
            expect_failed(&outcome, field);
            assert!(registry.pushes().is_empty(), "{field}: nothing is pushed");
        }
    }

    #[tokio::test]
    async fn dir_status_controls_readiness() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let d = importing("abc", 1);
        let registry = MemoryRegistry::new();
        let source = DirArtifacts::new(root.path().to_path_buf(), 1 << 20);
        assert!(matches!(
            import_build(&d, &source, &registry, work.path()).await,
            Err(ImportError::NotReady(_))
        ));
        let base = root.path().join(&d.release_id);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join(STATUS_JSON), br#"{"state":"running"}"#).unwrap();
        assert!(matches!(
            import_build(&d, &source, &registry, work.path()).await,
            Err(ImportError::NotReady(_))
        ));
        std::fs::write(
            base.join(STATUS_JSON),
            br#"{"state":"failed","message":"tests failed"}"#,
        )
        .unwrap();
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        expect_failed(&outcome, "tests failed");
        assert!(registry.pushes().is_empty());
    }

    #[test]
    fn a_zip_of_anything_but_the_two_files_is_rejected() {
        let evidence = br#"{}"#.as_slice();
        // Only names and sizes matter here; the limit below is 32 bytes.
        let image: &[u8] = b"image bytes";
        let good = zip_bytes(&[(IMAGE_TAR, image), (EVIDENCE_JSON, evidence)]);
        let end = good.len() - 22;
        // The entry count that says the real one is in a zip64 record.
        let mut zip64 = good.clone();
        zip64[end + 8..end + 12].copy_from_slice(&[0xff; 4]);
        let mut large_directory = good.clone();
        large_directory[end + 14] = 0xff;
        let trailing = [good.as_slice(), b"x"].concat();
        let two = |a, b| zip_bytes(&[a, b]);
        for (needle, zip) in [
            ("valid zip", b"not a zip".to_vec()),
            ("exactly", trailing),
            ("exactly", zip64),
            ("exactly", large_directory),
            ("exactly", zip_bytes(&[(IMAGE_TAR, image)])),
            (
                "exactly",
                zip_bytes(&[(IMAGE_TAR, image), (EVIDENCE_JSON, evidence), ("x", b"x")]),
            ),
            (
                "evidence.json",
                two((IMAGE_TAR, image), ("extra.txt", b"x")),
            ),
            (
                "image.tar",
                two(("../image.tar", image), (EVIDENCE_JSON, evidence)),
            ),
            (
                "image.tar",
                two(("dir/image.tar", image), (EVIDENCE_JSON, evidence)),
            ),
            (
                "larger than",
                two((IMAGE_TAR, &[0u8; 64]), (EVIDENCE_JSON, evidence)),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let zip_path = dir.path().join("artifact.zip");
            std::fs::write(&zip_path, zip).unwrap();
            let out = dir.path().join("out");
            std::fs::create_dir(&out).unwrap();
            match extract_artifact(&zip_path, &out, 32) {
                Err(ImportError::Rejected(m)) => assert!(m.contains(needle), "{m} / {needle}"),
                other => panic!("{needle}: expected rejection, got {other:?}"),
            }
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    // --- GitHub fake -------------------------------------------------------

    use axum::extract::{Path as AxPath, State};
    use axum::http::{HeaderMap as AxHeaders, StatusCode as AxStatus};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::{Json, Router};

    type Seen = Arc<Mutex<Vec<Option<String>>>>;

    #[derive(Clone)]
    struct GhState {
        run: Arc<Mutex<serde_json::Value>>,
        blob_origin: String,
        blob_auth: Seen,
        api_auth: Seen,
        /// Where the download redirects instead of the blob server.
        redirect: Arc<Mutex<Option<String>>>,
        /// GitHub does not know the run.
        unknown_run: Arc<Mutex<bool>>,
    }

    fn auth_of(h: &AxHeaders) -> Option<String> {
        h.get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}")
    }

    async fn github_fake(zip: Vec<u8>, run: serde_json::Value) -> (String, GhState) {
        let blob_auth = Arc::new(Mutex::new(Vec::new()));
        let blob_state = (Arc::new(zip), blob_auth.clone());
        // The download redirects to a second origin, like GitHub's blob storage.
        let blob = Router::new()
            .route(
                "/blob/{id}",
                get(
                    |State((zip, seen)): State<(Arc<Vec<u8>>, Seen)>,
                     headers: AxHeaders| async move {
                        seen.lock().unwrap().push(auth_of(&headers));
                        zip.as_ref().clone()
                    },
                ),
            )
            .with_state(blob_state);
        let blob_origin = serve(blob).await;
        let state = GhState {
            run: Arc::new(Mutex::new(run)),
            blob_origin,
            blob_auth,
            api_auth: Arc::new(Mutex::new(Vec::new())),
            redirect: Arc::new(Mutex::new(None)),
            unknown_run: Arc::new(Mutex::new(false)),
        };
        let api = Router::new()
            .route(
                "/api/repos/{owner}/{repo}/actions/runs/{run}",
                get(|State(s): State<GhState>, headers: AxHeaders| async move {
                    s.api_auth.lock().unwrap().push(auth_of(&headers));
                    if *s.unknown_run.lock().unwrap() {
                        return AxStatus::NOT_FOUND.into_response();
                    }
                    Json(s.run.lock().unwrap().clone()).into_response()
                }),
            )
            .route(
                "/api/repos/{owner}/{repo}/actions/runs/{run}/artifacts",
                get(|State(s): State<GhState>, headers: AxHeaders| async move {
                    s.api_auth.lock().unwrap().push(auth_of(&headers));
                    Json(serde_json::json!({"artifacts": [
                        {"id": 1, "name": "tree", "expired": false},
                        {"id": 7, "name": "build-rel-abc-1", "expired": false},
                    ]}))
                }),
            )
            .route(
                "/api/repos/{owner}/{repo}/actions/artifacts/{id}/zip",
                get(
                    |State(s): State<GhState>,
                     AxPath((_o, _r, id)): AxPath<(String, String, u64)>,
                     headers: AxHeaders| async move {
                        s.api_auth.lock().unwrap().push(auth_of(&headers));
                        if auth_of(&headers).is_none() {
                            return AxStatus::UNAUTHORIZED.into_response();
                        }
                        let mut resp: Response = AxStatus::FOUND.into_response();
                        let location = s
                            .redirect
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| format!("{}/blob/{id}", s.blob_origin));
                        resp.headers_mut()
                            .insert("location", location.parse().unwrap());
                        resp
                    },
                ),
            )
            .with_state(state.clone());
        let origin = serve(api).await;
        (format!("{origin}/api"), state)
    }

    fn good_run() -> serde_json::Value {
        serde_json::json!({
            "id": 9001, "status": "completed", "conclusion": "success", "run_attempt": 2,
            "path": ".github/workflows/app-release.yml", "event": "workflow_dispatch",
            "head_branch": "main", "head_sha": "f".repeat(40)
        })
    }

    fn run_with(changes: serde_json::Value) -> serde_json::Value {
        let mut run = good_run();
        for (k, v) in changes.as_object().unwrap() {
            run[k] = v.clone();
        }
        run
    }

    /// A source over a GitHub that serves `run` and the artifact of `d`.
    async fn github_source(
        d: &DesiredDeployment,
        max_bytes: u64,
    ) -> (GitHubArtifacts, GhState, tempfile::TempDir) {
        let evidence = serde_json::to_vec(&evidence_for(d, image_tar())).unwrap();
        let zip = zip_bytes(&[(IMAGE_TAR, image_tar()), (EVIDENCE_JSON, &evidence)]);
        let (api, state) = github_fake(zip, good_run()).await;
        let tokens = tempfile::tempdir().unwrap();
        let token_file = tokens.path().join("gh-token");
        std::fs::write(&token_file, "ghs_example\n").unwrap();
        let source = GitHubArtifacts::new(&api, token_file, pipeline(), max_bytes).unwrap();
        (source, state, tokens)
    }

    #[tokio::test]
    async fn github_import_downloads_the_named_artifact_without_leaking_the_token() {
        let d = importing("abc", 1);
        let (source, state, _tokens) = github_source(&d, 1 << 20).await;
        let work = tempfile::tempdir().unwrap();
        let registry = MemoryRegistry::new();
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        assert!(matches!(outcome, BuiltOutcome::Imported(_)), "{outcome:?}");
        assert_eq!(registry.pushes(), vec!["abc:r1".to_string()]);
        let api_auth = state.api_auth.lock().unwrap();
        assert!(!api_auth.is_empty());
        assert!(api_auth
            .iter()
            .all(|a| a.as_deref() == Some("Bearer ghs_example")));
        assert_eq!(*state.blob_auth.lock().unwrap(), vec![None]);
        assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn github_artifact_over_the_size_cap_is_rejected() {
        let d = importing("abc", 1);
        let (source, _state, _tokens) = github_source(&d, 16).await;
        let work = tempfile::tempdir().unwrap();
        let registry = MemoryRegistry::new();
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        expect_failed(&outcome, "limit");
        assert!(registry.pushes().is_empty());
    }

    #[tokio::test]
    async fn only_successful_dispatched_runs_of_the_release_workflow_are_imported() {
        let d = importing("abc", 1);
        let (source, state, _tokens) = github_source(&d, 1 << 20).await;
        let work = tempfile::tempdir().unwrap();
        let registry = MemoryRegistry::new();
        for (change, needle) in [
            (serde_json::json!({"conclusion": "failure"}), "conclusion"),
            (serde_json::json!({"run_attempt": 3}), "attempt"),
            (
                serde_json::json!({"path": ".github/workflows/ci.yml"}),
                "workflow",
            ),
            (serde_json::json!({"path": null}), "workflow"),
            (serde_json::json!({"event": "pull_request"}), "event"),
            (serde_json::json!({"head_branch": "feature"}), "branch"),
            (serde_json::json!({"head_sha": null}), "head commit"),
            // The run is genuine but the evidence names another pipeline commit.
            (
                serde_json::json!({"head_sha": "e".repeat(40)}),
                "pipeline_commit",
            ),
        ] {
            *state.run.lock().unwrap() = run_with(change);
            let outcome = import_build(&d, &source, &registry, work.path())
                .await
                .unwrap();
            expect_failed(&outcome, needle);
        }
        // Nothing was downloaded for a run that fails a check on the run itself.
        assert_eq!(*state.blob_auth.lock().unwrap(), vec![None]);

        // An artifact name that does not match exactly is never used.
        *state.run.lock().unwrap() = good_run();
        let mut other = d.clone();
        other.build.as_mut().unwrap().artifact_name = "build-rel-abc".into();
        let outcome = import_build(&other, &source, &registry, work.path())
            .await
            .unwrap();
        expect_failed(&outcome, "no artifact named");
        assert!(registry.pushes().is_empty());

        // GitHub may append the ref to the workflow path.
        *state.run.lock().unwrap() = run_with(
            serde_json::json!({"path": ".github/workflows/app-release.yml@refs/heads/main"}),
        );
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        assert!(matches!(outcome, BuiltOutcome::Imported(_)), "{outcome:?}");
    }

    #[tokio::test]
    async fn an_unfinished_or_unknown_run_is_tried_again() {
        let d = importing("abc", 1);
        let (source, state, _tokens) = github_source(&d, 1 << 20).await;
        let work = tempfile::tempdir().unwrap();
        let registry = MemoryRegistry::new();
        *state.run.lock().unwrap() =
            run_with(serde_json::json!({"status": "in_progress", "conclusion": null}));
        let result = import_build(&d, &source, &registry, work.path()).await;
        assert!(
            matches!(result, Err(ImportError::NotReady(_))),
            "{result:?}"
        );
        // GitHub also answers 404 while the token lacks access.
        *state.unknown_run.lock().unwrap() = true;
        let result = import_build(&d, &source, &registry, work.path()).await;
        assert!(
            matches!(result, Err(ImportError::Transient(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn signed_download_urls_never_appear_in_errors() {
        let d = importing("abc", 1);
        let (source, state, _tokens) = github_source(&d, 1 << 20).await;
        // A port nothing listens on: the connection fails with the signed URL in reqwest's error.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        *state.redirect.lock().unwrap() = Some(format!(
            "http://127.0.0.1:{port}/blob/7?sv=2024&sig=SECRET-SIGNATURE"
        ));
        let work = tempfile::tempdir().unwrap();
        let registry = MemoryRegistry::new();
        let err = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap_err();
        let text = format!("{err:#} {err:?}");
        assert!(text.contains("GitHub request"), "{text}");
        assert!(!text.contains("SECRET-SIGNATURE"), "{text}");
        assert!(!text.contains("sig="), "{text}");
    }

    #[tokio::test]
    async fn a_compressed_archive_never_reaches_the_registry() {
        let d = importing("abc", 1);
        // The gzip magic: skopeo would unpack this, whatever its real size.
        let image = [&[0x1f, 0x8b, 8][..], &[0u8; 1024]].concat();
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        write_dir_artifact(root.path(), &d, &evidence_for(&d, &image));
        std::fs::write(root.path().join(&d.release_id).join(IMAGE_TAR), &image).unwrap();
        let registry = MemoryRegistry::new();
        let source = DirArtifacts::new(root.path().to_path_buf(), 1 << 20);
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        expect_failed(&outcome, "uncompressed tar");
        assert!(registry.pushes().is_empty());
    }
}
