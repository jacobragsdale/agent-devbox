//! Import of a build artifact into the dev registry.
//!
//! The build job has no publish credentials, so the dev deployer fetches its artifact
//! (`image.tar`, an OCI archive, and `evidence.json`), checks where the run came from, the
//! evidence against the desired record, the archive's SHA-256 and its layout, and only then
//! pushes with `skopeo`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_devbox_protocol::{
    BuildEvidence, BuildFailedReport, BuildRef, BuiltOutcome, BuiltReport, DesiredDeployment,
};
use anyhow::{anyhow, Context};
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, LOCATION, USER_AGENT};
use reqwest::StatusCode;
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
const MAX_REDIRECTS: usize = 5;
/// An artifact holds exactly `image.tar` and `evidence.json`.
const MAX_ZIP_ENTRIES: u16 = 2;
const MAX_CENTRAL_DIRECTORY_BYTES: u32 = 64 * 1024;
const EOCD_LEN: usize = 22;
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
    async fn fetch(&self, build: &BuildRef, scratch: &Path) -> Result<Fetched, ImportError>;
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

#[derive(Debug, Deserialize)]
struct RunInfo {
    id: u64,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    run_attempt: Option<u32>,
    #[serde(default)]
    repository: Option<RepoInfo>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    head_branch: Option<String>,
    #[serde(default)]
    head_sha: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RepoInfo {
    full_name: String,
}

#[derive(Debug, Deserialize)]
struct ArtifactList {
    #[serde(default)]
    artifacts: Vec<ArtifactInfo>,
}

#[derive(Debug, Deserialize)]
struct ArtifactInfo {
    id: u64,
    name: String,
    #[serde(default)]
    size_in_bytes: u64,
    archive_download_url: String,
    #[serde(default)]
    expired: bool,
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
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
        // Redirects are followed by hand so the token is only ever sent to the API origin.
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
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

    fn repo_url(&self, path: &str) -> anyhow::Result<Url> {
        Ok(self
            .api
            .join(&format!("repos/{}/{path}", self.pipeline.repo))?)
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: Url,
        token: &str,
    ) -> Result<T, ImportError> {
        let resp = self
            .http
            .get(url.clone())
            .bearer_auth(token)
            .header(ACCEPT, "application/vnd.github+json")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| anyhow!("GitHub request {}: {}", url.path(), e.without_url()))?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Err(ImportError::Rejected(format!(
                "GitHub has no {} in the pipeline repository",
                url.path()
            )));
        }
        if !status.is_success() {
            return Err(anyhow!("GitHub {} answered {status}", url.path()).into());
        }
        let bytes = crate::api::read_bounded(resp, MAX_API_BYTES).await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| anyhow!("GitHub {} returned unexpected JSON: {e}", url.path()).into())
    }

    async fn download(&self, start: Url, token: &str, dest: &Path) -> Result<(), ImportError> {
        let mut url = start;
        for _ in 0..=MAX_REDIRECTS {
            let mut req = self.http.get(url.clone());
            if same_origin(&url, &self.api) {
                req = req.bearer_auth(token);
            }
            // Blob storage URLs carry a signature; reqwest errors would print them.
            let resp = req
                .send()
                .await
                .map_err(|e| anyhow!("artifact download: {}", e.without_url()))?;
            let status = resp.status();
            if status.is_redirection() {
                let location = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("artifact redirect without a location"))?;
                url = url
                    .join(location)
                    .map_err(|e| anyhow!("artifact redirect location: {e}"))?;
                if !matches!(url.scheme(), "https" | "http") {
                    return Err(ImportError::Rejected(
                        "artifact redirect to an unsupported scheme".into(),
                    ));
                }
                continue;
            }
            if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
                return Err(ImportError::Rejected(
                    "the build artifact is no longer available".into(),
                ));
            }
            if !status.is_success() {
                return Err(anyhow!("artifact download answered {status}").into());
            }
            if resp.content_length().is_some_and(|n| n > self.max_bytes) {
                return Err(ImportError::Rejected(format!(
                    "the build artifact is larger than {} bytes",
                    self.max_bytes
                )));
            }
            let mut file = tokio::fs::File::create(dest)
                .await
                .context("create artifact download file")?;
            let mut resp = resp;
            let mut written: u64 = 0;
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| anyhow!("artifact download: {}", e.without_url()))?
            {
                written += chunk.len() as u64;
                if written > self.max_bytes {
                    return Err(ImportError::Rejected(format!(
                        "the build artifact is larger than {} bytes",
                        self.max_bytes
                    )));
                }
                file.write_all(&chunk)
                    .await
                    .context("write artifact download")?;
            }
            file.sync_all().await.context("flush artifact download")?;
            return Ok(());
        }
        Err(anyhow!("artifact download redirected more than {MAX_REDIRECTS} times").into())
    }
}

#[async_trait]
impl ArtifactSource for GitHubArtifacts {
    async fn fetch(&self, build: &BuildRef, scratch: &Path) -> Result<Fetched, ImportError> {
        let token = crate::api::read_token(&self.token_file)
            .await
            .context("--github-token-file")?;

        let run: RunInfo = self
            .get_json(
                self.repo_url(&format!("actions/runs/{}", build.run_id))?,
                &token,
            )
            .await?;
        if run.id != build.run_id {
            return Err(ImportError::Rejected(format!(
                "GitHub returned run {} for run {}",
                run.id, build.run_id
            )));
        }
        let repo = run.repository.map(|r| r.full_name).unwrap_or_default();
        if !repo.eq_ignore_ascii_case(&self.pipeline.repo) {
            return Err(ImportError::Rejected(format!(
                "run {} belongs to {} instead of the pipeline repository",
                build.run_id,
                shown(&repo)
            )));
        }
        let status = run.status.unwrap_or_default();
        if status != "completed" {
            return Err(ImportError::NotReady(format!(
                "run {} is {}",
                build.run_id,
                shown(&status)
            )));
        }
        let conclusion = run.conclusion.unwrap_or_default();
        if conclusion != "success" {
            return Err(ImportError::Rejected(format!(
                "build run {} concluded {}",
                build.run_id,
                shown(&conclusion)
            )));
        }
        if run.run_attempt != Some(build.run_attempt) {
            return Err(ImportError::Rejected(format!(
                "run {} is at attempt {} but the release expects attempt {}",
                build.run_id,
                run.run_attempt.unwrap_or(0),
                build.run_attempt
            )));
        }
        // Only the release workflow, dispatched by the API on the pipeline branch, builds
        // images: a run of another workflow or from a pull request may not be imported.
        let path = run.path.unwrap_or_default();
        let workflow = path.split_once('@').map_or(path.as_str(), |(p, _)| p);
        if workflow != self.pipeline.workflow {
            return Err(ImportError::Rejected(format!(
                "run {} is of workflow {} instead of the release workflow",
                build.run_id,
                shown(&path)
            )));
        }
        let event = run.event.unwrap_or_default();
        if event != "workflow_dispatch" {
            return Err(ImportError::Rejected(format!(
                "run {} was triggered by {} instead of workflow_dispatch",
                build.run_id,
                shown(&event)
            )));
        }
        let branch = run.head_branch.unwrap_or_default();
        if branch != self.pipeline.git_ref {
            return Err(ImportError::Rejected(format!(
                "run {} ran on branch {} instead of the pipeline branch",
                build.run_id,
                shown(&branch)
            )));
        }
        let head_sha = run.head_sha.unwrap_or_default();
        if !is_commit(&head_sha) {
            return Err(ImportError::Rejected(format!(
                "run {} has no valid head commit",
                build.run_id
            )));
        }

        let list: ArtifactList = self
            .get_json(
                self.repo_url(&format!(
                    "actions/runs/{}/artifacts?per_page=100",
                    build.run_id
                ))?,
                &token,
            )
            .await?;
        // A re-run can upload the same name again; the newest belongs to the latest attempt,
        // and the evidence check below pins the attempt either way.
        let artifact = list
            .artifacts
            .into_iter()
            .filter(|a| a.name == build.artifact_name)
            .max_by_key(|a| a.id)
            .ok_or_else(|| {
                ImportError::Rejected(format!(
                    "run {} has no artifact named {}",
                    build.run_id,
                    shown(&build.artifact_name)
                ))
            })?;
        if artifact.expired {
            return Err(ImportError::Rejected(format!(
                "artifact {} of run {} has expired",
                shown(&artifact.name),
                build.run_id
            )));
        }
        if artifact.size_in_bytes > self.max_bytes {
            return Err(ImportError::Rejected(format!(
                "artifact is {} bytes, above the {} byte limit",
                artifact.size_in_bytes, self.max_bytes
            )));
        }
        let download = Url::parse(&artifact.archive_download_url)
            .map_err(|_| ImportError::Rejected("artifact download URL is invalid".into()))?;
        if !same_origin(&download, &self.api) {
            return Err(ImportError::Rejected(
                "artifact download URL is not on the GitHub API origin".into(),
            ));
        }

        let zip_path = scratch.join("artifact.zip");
        self.download(download, &token, &zip_path).await?;
        let dest = scratch.to_path_buf();
        let max = self.max_bytes;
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

fn is_commit(raw: &str) -> bool {
    matches!(raw.len(), 40 | 64)
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Reads the zip's end-of-central-directory record before the zip reader sees the file, so
/// an archive that declares many entries or a large directory is refused without parsing it.
/// Zip64 is refused: two entries under the size cap never need it.
fn check_zip_directory(file: &mut File) -> Result<(), ImportError> {
    let not_zip = || ImportError::Rejected("artifact is not a valid zip".into());
    let len = file.metadata().context("stat artifact zip")?.len();
    if len < EOCD_LEN as u64 {
        return Err(not_zip());
    }
    let tail_len = len.min((EOCD_LEN + usize::from(u16::MAX)) as u64);
    file.seek(SeekFrom::Start(len - tail_len))
        .context("seek artifact zip")?;
    let mut tail = vec![0u8; tail_len as usize];
    file.read_exact(&mut tail).context("read artifact zip")?;
    let at = (0..=tail.len() - EOCD_LEN)
        .rev()
        .find(|&i| {
            tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06]
                && i + EOCD_LEN + usize::from(u16::from_le_bytes([tail[i + 20], tail[i + 21]]))
                    == tail.len()
        })
        .ok_or_else(not_zip)?;
    let u16_at = |o: usize| u16::from_le_bytes([tail[at + o], tail[at + o + 1]]);
    let u32_at = |o: usize| {
        u32::from_le_bytes([
            tail[at + o],
            tail[at + o + 1],
            tail[at + o + 2],
            tail[at + o + 3],
        ])
    };
    let (disk, cd_disk, on_disk, total) = (u16_at(4), u16_at(6), u16_at(8), u16_at(10));
    let (cd_size, cd_offset) = (u32_at(12), u32_at(16));
    let zip64_locator = at >= 20 && tail[at - 20..at - 16] == [0x50, 0x4b, 0x06, 0x07];
    if zip64_locator || total == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
        return Err(ImportError::Rejected(
            "artifact is a zip64 archive; only image.tar and evidence.json under the size cap are accepted".into(),
        ));
    }
    if disk != 0 || cd_disk != 0 || on_disk != total {
        return Err(ImportError::Rejected("artifact is a multi-part zip".into()));
    }
    if total > MAX_ZIP_ENTRIES {
        return Err(ImportError::Rejected(format!(
            "artifact has {total} entries; only image.tar and evidence.json are accepted"
        )));
    }
    if cd_size > MAX_CENTRAL_DIRECTORY_BYTES || u64::from(cd_offset) + u64::from(cd_size) > len {
        return Err(ImportError::Rejected(
            "artifact zip directory is malformed".into(),
        ));
    }
    file.seek(SeekFrom::Start(0)).context("seek artifact zip")?;
    Ok(())
}

/// Unpacks exactly `image.tar` and `evidence.json` from a workflow artifact zip.
/// Any other entry, any path separator, a link or a directory rejects the whole artifact.
/// Entry count, names and declared sizes are all checked before anything is decompressed.
pub fn extract_artifact(
    zip_path: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<Fetched, ImportError> {
    let mut file = File::open(zip_path).context("open artifact zip")?;
    check_zip_directory(&mut file)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| ImportError::Rejected(format!("artifact is not a valid zip: {e}")))?;
    let mut seen_image = false;
    let mut seen_evidence = false;
    let mut declared: u64 = 0;
    for index in 0..archive.len() {
        let entry = archive
            .by_index_raw(index)
            .map_err(|e| ImportError::Rejected(format!("artifact zip entry {index}: {e}")))?;
        let name = entry.name().to_string();
        if name.contains('/') || name.contains('\\') || name.contains("..") || name.contains('\0') {
            return Err(ImportError::Rejected(format!(
                "artifact entry {} has a path; only image.tar and evidence.json are accepted",
                shown(&name)
            )));
        }
        let (seen, limit) = match name.as_str() {
            IMAGE_TAR => (&mut seen_image, max_bytes),
            EVIDENCE_JSON => (&mut seen_evidence, MAX_EVIDENCE_BYTES),
            _ => {
                return Err(ImportError::Rejected(format!(
                    "artifact has an unexpected entry {}; only image.tar and evidence.json are accepted",
                    shown(&name)
                )))
            }
        };
        if *seen {
            return Err(ImportError::Rejected(format!("artifact has {name} twice")));
        }
        *seen = true;
        if entry.is_dir() || entry.is_symlink() {
            return Err(ImportError::Rejected(format!(
                "artifact entry {name} is not a regular file"
            )));
        }
        if entry.enclosed_name().as_deref() != Some(Path::new(&name)) {
            return Err(ImportError::Rejected(format!(
                "artifact entry {} escapes the extraction directory",
                shown(&name)
            )));
        }
        if entry.size() > limit {
            return Err(ImportError::Rejected(format!(
                "artifact entry {name} is larger than {limit} bytes"
            )));
        }
        declared = declared.saturating_add(entry.size());
    }
    if !(seen_image && seen_evidence) {
        return Err(ImportError::Rejected(
            "artifact must contain image.tar and evidence.json".into(),
        ));
    }
    if declared > max_bytes.saturating_add(MAX_EVIDENCE_BYTES) {
        return Err(ImportError::Rejected(format!(
            "artifact unpacks to {declared} bytes, above the {max_bytes} byte limit"
        )));
    }
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| ImportError::Rejected(format!("artifact zip entry {index}: {e}")))?;
        let name = entry.name().to_string();
        let limit = if name == IMAGE_TAR {
            max_bytes
        } else {
            MAX_EVIDENCE_BYTES
        };
        let out_path = dest.join(&name);
        let mut out = File::create_new(&out_path)
            .with_context(|| format!("create {}", out_path.display()))?;
        // The declared size was checked; the stream is capped in case it lies.
        let copied = std::io::copy(&mut (&mut entry).take(limit + 1), &mut out)
            .with_context(|| format!("unpack {name}"))?;
        if copied > limit {
            return Err(ImportError::Rejected(format!(
                "artifact entry {name} is larger than {limit} bytes"
            )));
        }
        out.sync_all().with_context(|| format!("flush {name}"))?;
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
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            if meta.len() > max {
                Err(ImportError::Rejected(format!(
                    "{} is larger than {max} bytes",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )))
            } else {
                Ok(())
            }
        }
        Ok(_) => Err(ImportError::Rejected(format!(
            "{} is not a regular file",
            path.file_name().unwrap_or_default().to_string_lossy()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ImportError::Rejected(format!(
            "the build succeeded but {} is missing",
            path.file_name().unwrap_or_default().to_string_lossy()
        ))),
        Err(e) => Err(anyhow!("stat {}: {e}", path.display()).into()),
    }
}

#[async_trait]
impl ArtifactSource for DirArtifacts {
    async fn fetch(&self, build: &BuildRef, _scratch: &Path) -> Result<Fetched, ImportError> {
        if !is_release_id(&build.release_id) {
            return Err(ImportError::Rejected(
                "release_id cannot name an artifact directory".into(),
            ));
        }
        let base = self.dir.join(&build.release_id);
        let status_path = base.join(STATUS_JSON);
        let raw = match tokio::fs::read(&status_path).await {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ImportError::NotReady("no local build status yet".into()))
            }
            Err(e) => return Err(anyhow!("read {}: {e}", status_path.display()).into()),
        };
        if raw.len() > 64 * 1024 {
            return Err(ImportError::Rejected("status.json is too large".into()));
        }
        let status: LocalStatus = serde_json::from_slice(&raw)
            .map_err(|e| ImportError::Rejected(format!("status.json is not valid: {e}")))?;
        match status.state.as_str() {
            "succeeded" => {}
            "failed" => {
                return Err(ImportError::Rejected(format!(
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
pub fn verify_evidence(
    desired: &DesiredDeployment,
    build: &BuildRef,
    evidence: &BuildEvidence,
    pipeline_commit: Option<&str>,
) -> Result<(), String> {
    fn differs(field: &str, found: &str, expected: &str) -> String {
        format!(
            "evidence {field} is {} but the release expects {}",
            shown(found),
            shown(expected)
        )
    }
    if evidence.app_id != desired.app_id {
        return Err(differs("app_id", &evidence.app_id, &desired.app_id));
    }
    if evidence.release_id != desired.release_id {
        return Err(differs(
            "release_id",
            &evidence.release_id,
            &desired.release_id,
        ));
    }
    if evidence.repo_id != desired.repo_id {
        return Err(differs(
            "repo_id",
            &evidence.repo_id.to_string(),
            &desired.repo_id.to_string(),
        ));
    }
    if evidence.source_commit != desired.source_commit {
        return Err(differs(
            "source_commit",
            &evidence.source_commit,
            &desired.source_commit,
        ));
    }
    if evidence.run_id != build.run_id {
        return Err(differs(
            "run_id",
            &evidence.run_id.to_string(),
            &build.run_id.to_string(),
        ));
    }
    if evidence.run_attempt != build.run_attempt {
        return Err(differs(
            "run_attempt",
            &evidence.run_attempt.to_string(),
            &build.run_attempt.to_string(),
        ));
    }
    if let Some(commit) = pipeline_commit {
        if !evidence.pipeline_commit.eq_ignore_ascii_case(commit) {
            return Err(differs(
                "pipeline_commit",
                &evidence.pipeline_commit,
                commit,
            ));
        }
    }
    if evidence.checks.is_empty() {
        return Err("evidence lists no build checks".into());
    }
    if let Some(check) = evidence.checks.iter().find(|c| !c.passed) {
        return Err(format!("build check {} failed", shown(&check.name)));
    }
    Ok(())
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

fn failed(desired: &DesiredDeployment, message: String) -> BuiltOutcome {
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
    let build = desired
        .build
        .as_ref()
        .ok_or_else(|| anyhow!("release has no build to import"))?;
    if build.release_id != desired.release_id {
        return Ok(failed(
            desired,
            "build release_id differs from the release".into(),
        ));
    }
    let scratch = tempfile::Builder::new()
        .prefix("import-")
        .tempdir_in(work_dir)
        .context("create import scratch directory")?;

    let fetched = match source.fetch(build, scratch.path()).await {
        Ok(f) => f,
        Err(ImportError::Rejected(message)) => return Ok(failed(desired, message)),
        Err(e) => return Err(e),
    };

    let evidence_bytes = {
        let file = File::open(&fetched.evidence_json).context("open evidence.json")?;
        let mut bytes = Vec::new();
        file.take(MAX_EVIDENCE_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("read evidence.json")?;
        bytes
    };
    if evidence_bytes.len() as u64 > MAX_EVIDENCE_BYTES {
        return Ok(failed(desired, "evidence.json is too large".into()));
    }
    let evidence: BuildEvidence = match serde_json::from_slice(&evidence_bytes) {
        Ok(e) => e,
        Err(e) => return Ok(failed(desired, format!("evidence.json is not valid: {e}"))),
    };
    if let Err(message) = verify_evidence(
        desired,
        build,
        &evidence,
        fetched.pipeline_commit.as_deref(),
    ) {
        return Ok(failed(desired, message));
    }

    let image = fetched.image_tar.clone();
    let actual = tokio::task::spawn_blocking(move || sha256_file(&image))
        .await
        .map_err(|e| anyhow!("hash task: {e}"))?
        .context("hash image.tar")?;
    let expected = evidence
        .image_tar_sha256
        .strip_prefix("sha256:")
        .unwrap_or(&evidence.image_tar_sha256)
        .to_ascii_lowercase();
    if actual != expected {
        return Ok(failed(
            desired,
            format!(
                "image.tar SHA-256 is {actual} but evidence image_tar_sha256 is {}",
                shown(&expected)
            ),
        ));
    }

    let image = fetched.image_tar.clone();
    let layout = match tokio::task::spawn_blocking(move || crate::oci::inspect_file(&image))
        .await
        .map_err(|e| anyhow!("inspect task: {e}"))?
    {
        Ok(summary) => summary,
        Err(message) => {
            return Ok(failed(
                desired,
                format!("image.tar is not an accepted OCI image layout: {message}"),
            ))
        }
    };

    let digest = registry
        .import_archive(&fetched.image_tar, &desired.app_id, desired.release_number)
        .await
        .map_err(ImportError::Transient)?;
    if !is_image_digest(&digest) {
        return Err(anyhow!("registry returned an invalid digest").into());
    }
    // The tar is bound to the evidence by its SHA-256 and holds one manifest; the registry
    // must have stored exactly that manifest.
    if digest != layout.manifest_digest {
        return Ok(failed(
            desired,
            format!(
                "the registry stored {digest} but image.tar's manifest is {}",
                layout.manifest_digest
            ),
        ));
    }
    drop(scratch);
    Ok(BuiltOutcome::Imported(BuiltReport {
        app_id: desired.app_id.clone(),
        release_id: desired.release_id.clone(),
        image_digest: digest,
        evidence,
    }))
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

    /// A valid single-image OCI archive shared by the tests.
    pub(crate) fn image_tar() -> &'static [u8] {
        &sample().0
    }

    /// The manifest digest of [`image_tar`].
    pub(crate) fn image_digest() -> &'static str {
        &sample().1
    }

    fn sample() -> &'static (Vec<u8>, String) {
        static SAMPLE: std::sync::OnceLock<(Vec<u8>, String)> = std::sync::OnceLock::new();
        SAMPLE.get_or_init(|| crate::oci::tests::sample_image("app"))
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
        let expected = image_digest().to_string();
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
            ("SHA-256", |e| e.image_tar_sha256 = "0".repeat(64)),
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
    fn zip_with_extra_or_traversal_entries_is_rejected() {
        let evidence = br#"{}"#.as_slice();
        // Only names and sizes matter here; the limit below is 32 bytes.
        let image: &[u8] = b"image bytes";
        type Entries<'a> = Vec<(&'a str, &'a [u8])>;
        let cases: Vec<(&str, Entries)> = vec![
            (
                "unexpected entry",
                vec![(IMAGE_TAR, image), ("extra.txt", b"x")],
            ),
            (
                "has a path",
                vec![("../image.tar", image), (EVIDENCE_JSON, evidence)],
            ),
            (
                "has a path",
                vec![("dir/image.tar", image), (EVIDENCE_JSON, evidence)],
            ),
            (
                "has a path",
                vec![("..\\evidence.json", evidence), (IMAGE_TAR, image)],
            ),
            ("must contain", vec![(IMAGE_TAR, image)]),
            (
                "larger than",
                vec![(IMAGE_TAR, &[0u8; 64]), (EVIDENCE_JSON, evidence)],
            ),
        ];
        for (needle, entries) in cases {
            let dir = tempfile::tempdir().unwrap();
            let zip_path = dir.path().join("artifact.zip");
            std::fs::write(&zip_path, zip_bytes(&entries)).unwrap();
            let out = dir.path().join("out");
            std::fs::create_dir(&out).unwrap();
            match extract_artifact(&zip_path, &out, 32) {
                Err(ImportError::Rejected(m)) => assert!(m.contains(needle), "{m} / {needle}"),
                other => panic!("{needle}: expected rejection, got {other:?}"),
            }
            assert!(!dir.path().join("image.tar").exists());
            assert!(!dir.path().join("evidence.json").exists());
        }
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("artifact.zip");
        std::fs::write(&zip_path, b"not a zip").unwrap();
        assert!(matches!(
            extract_artifact(&zip_path, dir.path(), 1024),
            Err(ImportError::Rejected(_))
        ));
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
        zip: Arc<Vec<u8>>,
        run: Arc<Mutex<serde_json::Value>>,
        blob_origin: String,
        blob_auth: Seen,
        api_auth: Seen,
        /// Where the download redirects instead of the blob server.
        redirect: Arc<Mutex<Option<String>>>,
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
        let zip = Arc::new(zip);
        let blob_state = (zip.clone(), blob_auth.clone());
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
            zip,
            run: Arc::new(Mutex::new(run)),
            blob_origin,
            blob_auth,
            api_auth: Arc::new(Mutex::new(Vec::new())),
            redirect: Arc::new(Mutex::new(None)),
        };
        let api = Router::new()
            .route(
                "/api/repos/{owner}/{repo}/actions/runs/{run}",
                get(
                    |State(s): State<GhState>, headers: AxHeaders| async move {
                        s.api_auth.lock().unwrap().push(auth_of(&headers));
                        Json(s.run.lock().unwrap().clone())
                    },
                ),
            )
            .route(
                "/api/repos/{owner}/{repo}/actions/runs/{run}/artifacts",
                get(
                    |State(s): State<GhState>,
                     AxPath((owner, repo, _run)): AxPath<(String, String, u64)>,
                     headers: AxHeaders| async move {
                        s.api_auth.lock().unwrap().push(auth_of(&headers));
                        let host = headers
                            .get("host")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        Json(serde_json::json!({
                            "total_count": 2,
                            "artifacts": [
                                {"id": 1, "name": "tree", "size_in_bytes": 10, "expired": false,
                                 "archive_download_url": format!("http://{host}/api/repos/{owner}/{repo}/actions/artifacts/1/zip")},
                                {"id": 7, "name": "build-rel-abc-1", "size_in_bytes": s.zip.len(), "expired": false,
                                 "archive_download_url": format!("http://{host}/api/repos/{owner}/{repo}/actions/artifacts/7/zip")}
                            ]
                        }))
                    },
                ),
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
            "repository": {"full_name": "contoso/platform"},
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

    #[tokio::test]
    async fn github_import_downloads_the_named_artifact_without_leaking_the_token() {
        let d = importing("abc", 1);
        let evidence = evidence_for(&d, image_tar());
        let zip = zip_bytes(&[
            (IMAGE_TAR, image_tar()),
            (EVIDENCE_JSON, &serde_json::to_vec(&evidence).unwrap()),
        ]);
        let (api, state) = github_fake(zip, good_run()).await;
        let tokens = tempfile::tempdir().unwrap();
        let token_file = tokens.path().join("gh-token");
        std::fs::write(&token_file, "ghs_example\n").unwrap();
        let work = tempfile::tempdir().unwrap();
        let source = GitHubArtifacts::new(&api, token_file, pipeline(), 1 << 20).unwrap();
        let registry = MemoryRegistry::new();
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        assert!(matches!(outcome, BuiltOutcome::Imported(_)), "{outcome:?}");
        assert_eq!(registry.pushes(), vec!["abc:r1".to_string()]);
        assert!(state
            .api_auth
            .lock()
            .unwrap()
            .iter()
            .all(|a| a.as_deref() == Some("Bearer ghs_example")));
        assert_eq!(*state.blob_auth.lock().unwrap(), vec![None]);
        assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn github_run_state_is_checked() {
        let d = importing("abc", 1);
        let evidence = evidence_for(&d, image_tar());
        let zip = zip_bytes(&[
            (IMAGE_TAR, image_tar()),
            (EVIDENCE_JSON, &serde_json::to_vec(&evidence).unwrap()),
        ]);
        let (api, state) = github_fake(zip, good_run()).await;
        let tokens = tempfile::tempdir().unwrap();
        let token_file = tokens.path().join("gh-token");
        std::fs::write(&token_file, "ghs_example").unwrap();
        let work = tempfile::tempdir().unwrap();
        let source = GitHubArtifacts::new(&api, token_file, pipeline(), 1 << 20).unwrap();
        let registry = MemoryRegistry::new();

        *state.run.lock().unwrap() =
            run_with(serde_json::json!({"status": "in_progress", "conclusion": null}));
        assert!(matches!(
            import_build(&d, &source, &registry, work.path()).await,
            Err(ImportError::NotReady(_))
        ));

        for (run, needle) in [
            (
                run_with(serde_json::json!({"conclusion": "failure"})),
                "concluded",
            ),
            (run_with(serde_json::json!({"run_attempt": 3})), "attempt"),
            (
                run_with(serde_json::json!({"repository": {"full_name": "contoso/elsewhere"}})),
                "pipeline repository",
            ),
        ] {
            *state.run.lock().unwrap() = run;
            let outcome = import_build(&d, &source, &registry, work.path())
                .await
                .unwrap();
            expect_failed(&outcome, needle);
        }
        assert!(registry.pushes().is_empty());

        // An artifact name that does not match exactly is never used.
        *state.run.lock().unwrap() = good_run();
        let mut other = d.clone();
        other.build.as_mut().unwrap().artifact_name = "build-rel-abc".into();
        let outcome = import_build(&other, &source, &registry, work.path())
            .await
            .unwrap();
        expect_failed(&outcome, "no artifact named");
        assert!(registry.pushes().is_empty());
    }

    #[tokio::test]
    async fn github_artifact_over_the_size_cap_is_rejected() {
        let d = importing("abc", 1);
        let evidence = evidence_for(&d, image_tar());
        let zip = zip_bytes(&[
            (IMAGE_TAR, image_tar()),
            (EVIDENCE_JSON, &serde_json::to_vec(&evidence).unwrap()),
        ]);
        let (api, _state) = github_fake(zip, good_run()).await;
        let tokens = tempfile::tempdir().unwrap();
        let token_file = tokens.path().join("gh-token");
        std::fs::write(&token_file, "ghs_example").unwrap();
        let work = tempfile::tempdir().unwrap();
        let source = GitHubArtifacts::new(&api, token_file, pipeline(), 16).unwrap();
        let registry = MemoryRegistry::new();
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        expect_failed(&outcome, "limit");
        assert!(registry.pushes().is_empty());
    }

    async fn github_source(
        run: serde_json::Value,
        evidence: &BuildEvidence,
    ) -> (GitHubArtifacts, GhState, tempfile::TempDir) {
        let zip = zip_bytes(&[
            (IMAGE_TAR, image_tar()),
            (EVIDENCE_JSON, &serde_json::to_vec(evidence).unwrap()),
        ]);
        let (api, state) = github_fake(zip, run).await;
        let tokens = tempfile::tempdir().unwrap();
        let token_file = tokens.path().join("gh-token");
        std::fs::write(&token_file, "ghs_example").unwrap();
        let source = GitHubArtifacts::new(&api, token_file, pipeline(), 1 << 20).unwrap();
        (source, state, tokens)
    }

    #[tokio::test]
    async fn only_dispatched_runs_of_the_release_workflow_on_the_pipeline_branch_are_imported() {
        let d = importing("abc", 1);
        let evidence = evidence_for(&d, image_tar());
        let (source, state, _tokens) = github_source(good_run(), &evidence).await;
        let work = tempfile::tempdir().unwrap();
        let registry = MemoryRegistry::new();
        for (run, needle) in [
            (
                run_with(serde_json::json!({"path": ".github/workflows/ci.yml"})),
                "release workflow",
            ),
            (
                run_with(serde_json::json!({"path": null})),
                "release workflow",
            ),
            (
                run_with(serde_json::json!({"event": "pull_request"})),
                "workflow_dispatch",
            ),
            (
                run_with(serde_json::json!({"event": "push"})),
                "workflow_dispatch",
            ),
            (
                run_with(serde_json::json!({"head_branch": "feature"})),
                "pipeline branch",
            ),
            (
                run_with(serde_json::json!({"head_sha": "not-a-commit"})),
                "head commit",
            ),
            // The run is genuine but the evidence names another pipeline commit.
            (
                run_with(serde_json::json!({"head_sha": "e".repeat(40)})),
                "pipeline_commit",
            ),
        ] {
            *state.run.lock().unwrap() = run;
            let outcome = import_build(&d, &source, &registry, work.path())
                .await
                .unwrap();
            expect_failed(&outcome, needle);
        }
        assert!(registry.pushes().is_empty());
        // Nothing was downloaded for a run that fails a check on the run itself.
        assert_eq!(*state.blob_auth.lock().unwrap(), vec![None]);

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
    async fn signed_download_urls_never_appear_in_errors() {
        let d = importing("abc", 1);
        let evidence = evidence_for(&d, image_tar());
        let (source, state, _tokens) = github_source(good_run(), &evidence).await;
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
        assert!(text.contains("artifact download"), "{text}");
        assert!(!text.contains("SECRET-SIGNATURE"), "{text}");
        assert!(!text.contains("sig="), "{text}");
    }

    #[test]
    fn the_zip_directory_is_checked_before_any_entry_is_read() {
        let evidence = br#"{}"#.as_slice();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let three = zip_bytes(&[
            (IMAGE_TAR, image_tar()),
            (EVIDENCE_JSON, evidence),
            ("extra.txt", b"x"),
        ]);
        let zip_path = dir.path().join("three.zip");
        std::fs::write(&zip_path, &three).unwrap();
        match extract_artifact(&zip_path, &out, 1 << 20) {
            Err(ImportError::Rejected(m)) => assert!(m.contains("has 3 entries"), "{m}"),
            other => panic!("{other:?}"),
        }
        // A zip64 end record (here: the entry count sentinel) is refused outright.
        let mut zip64 = zip_bytes(&[(IMAGE_TAR, image_tar()), (EVIDENCE_JSON, evidence)]);
        let eocd = zip64.len() - EOCD_LEN;
        assert_eq!(zip64[eocd..eocd + 4], [0x50, 0x4b, 0x05, 0x06]);
        zip64[eocd + 8..eocd + 12].copy_from_slice(&[0xff; 4]);
        let zip_path = dir.path().join("zip64.zip");
        std::fs::write(&zip_path, &zip64).unwrap();
        match extract_artifact(&zip_path, &out, 1 << 20) {
            Err(ImportError::Rejected(m)) => assert!(m.contains("zip64"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn an_archive_that_is_not_an_oci_layout_never_reaches_the_registry() {
        let d = importing("abc", 1);
        let (with_link, _) = {
            let l = crate::oci::tests::layout("app");
            (l.tar_with(&[("blobs/sha256/evil", b'2', b"")]), l.digest())
        };
        for (image, needle) in [
            (
                b"pretend this is an OCI archive".to_vec(),
                "OCI image layout",
            ),
            (with_link, "link"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let work = tempfile::tempdir().unwrap();
            let base = root.path().join(&d.release_id);
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(base.join(IMAGE_TAR), &image).unwrap();
            std::fs::write(
                base.join(EVIDENCE_JSON),
                serde_json::to_vec(&evidence_for(&d, &image)).unwrap(),
            )
            .unwrap();
            std::fs::write(base.join(STATUS_JSON), br#"{"state":"succeeded"}"#).unwrap();
            let registry = MemoryRegistry::new();
            let source = DirArtifacts::new(root.path().to_path_buf(), 1 << 20);
            let outcome = import_build(&d, &source, &registry, work.path())
                .await
                .unwrap();
            expect_failed(&outcome, needle);
            assert!(registry.pushes().is_empty(), "{needle}");
        }
    }

    #[tokio::test]
    async fn the_registry_must_store_the_archives_manifest() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let d = importing("abc", 1);
        write_dir_artifact(root.path(), &d, &evidence_for(&d, image_tar()));
        let registry = MemoryRegistry::new();
        registry.set_import_digest(Some(crate::manifests::tests::digest('9')));
        let source = DirArtifacts::new(root.path().to_path_buf(), 1 << 20);
        let outcome = import_build(&d, &source, &registry, work.path())
            .await
            .unwrap();
        expect_failed(&outcome, "manifest is");
    }
}
