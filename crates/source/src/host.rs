use std::collections::BTreeMap;

use agent_devbox_protocol::stamps;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SourceError {
    #[error("not found: {0}")]
    NotFound(String),
    /// The host refused the request under its own rules (permissions, repository policy).
    #[error("refused by the source host: {0}")]
    Denied(String),
    #[error("invalid request: {0}")]
    Invalid(String),
    /// Network failure, rate limit or a 5xx. Safe to retry the same call.
    #[error("source host unavailable: {0}")]
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRef {
    /// Immutable host-assigned ID. The database records this, never the name.
    pub id: u64,
    pub full_name: String,
    pub private: bool,
    /// Must be false for an app repository: only the platform repository runs workflows.
    pub actions_enabled: bool,
    /// Custom properties (`agent_devbox_protocol::stamps::REPO_*`).
    pub properties: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionRepo {
    pub app_id: String,
    pub slug: String,
    pub env_id: String,
    pub description: String,
}

impl ProvisionRepo {
    /// What the repository is stamped with, so a restored database can find its app again.
    pub fn stamps(&self) -> BTreeMap<String, String> {
        [
            (stamps::REPO_APP_ID, &self.app_id),
            (stamps::REPO_SLUG, &self.slug),
            (stamps::REPO_ENV_ID, &self.env_id),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitFile {
    pub path: String,
    pub executable: bool,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeSource {
    /// The complete tree. A path that is absent does not exist in the commit.
    Files(Vec<CommitFile>),
    /// Reuse the tree of an existing commit in the same repository (restore).
    CopyOf(String),
}

/// Everything that determines a commit. The same spec always produces the same commit
/// ID, which is what makes a retried save land on one commit instead of two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSpec {
    pub parent: Option<String>,
    pub tree: TreeSource,
    /// Used as both author and committer.
    pub author: Signature,
    /// Second precision. Persist it before calling the host and reuse it on retry.
    pub timestamp: DateTime<Utc>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub path: String,
    pub executable: bool,
    pub blob_id: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub id: String,
    pub parent: Option<String>,
    pub message: String,
    pub author: Signature,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefAdvance {
    /// The branch moved from `expected_old` to `new`.
    Advanced,
    /// The branch already pointed at `new`. A retry after a lost response lands here.
    AlreadyAt,
    /// The branch points somewhere else. Nothing was changed.
    Conflict { actual: Option<String> },
    /// `new` does not descend from `expected_old`. Nothing was changed.
    NotFastForward,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildDispatch {
    /// Opaque, unique per release. The pipeline names its run after it.
    pub release_id: String,
    pub app_id: String,
    pub repo_id: u64,
    pub source_commit: String,
    pub template_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildRunState {
    Queued,
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRun {
    pub release_id: String,
    pub run_id: u64,
    pub run_attempt: u32,
    pub state: BuildRunState,
    /// Name of the artifact holding `image.tar` and `evidence.json`.
    pub artifact_name: String,
    /// Commit of the platform repository the workflow ran from.
    pub pipeline_commit: String,
    pub url: String,
    /// Why a failed build failed, when the host knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Where application source is stored and where its builds run.
///
/// Every method is safe to repeat with the same arguments.
#[async_trait]
pub trait SourceHost: Send + Sync {
    /// Short name for logs and status: `github`, `local`, `memory`.
    fn kind(&self) -> &'static str;

    /// Creates the private repository for an app and stamps it, or returns
    /// the repository already stamped with that app ID. Workflows are disabled on it.
    /// Never adopts a repository by name alone.
    async fn provision_repo(&self, req: &ProvisionRepo) -> Result<RepoRef, SourceError>;

    async fn get_repo(&self, repo_id: u64) -> Result<Option<RepoRef>, SourceError>;

    /// Every repository stamped with an app ID. Used to rebuild the mapping after a restore.
    async fn list_app_repos(&self) -> Result<Vec<RepoRef>, SourceError>;

    async fn read_ref(&self, repo_id: u64, branch: &str) -> Result<Option<String>, SourceError>;

    /// Stores the commit and returns its ID without moving any branch.
    async fn create_commit(&self, repo_id: u64, spec: &CommitSpec) -> Result<String, SourceError>;

    /// Moves `branch` from `expected_old` (`None`: the branch must not exist) to `new`.
    /// Never forces.
    async fn advance_ref(
        &self,
        repo_id: u64,
        branch: &str,
        expected_old: Option<&str>,
        new: &str,
    ) -> Result<RefAdvance, SourceError>;

    async fn read_tree(&self, repo_id: u64, commit: &str) -> Result<Vec<TreeEntry>, SourceError>;

    async fn read_file(
        &self,
        repo_id: u64,
        commit: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, SourceError>;

    /// Newest first, following first parents from `branch`.
    async fn list_commits(
        &self,
        repo_id: u64,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<CommitInfo>, SourceError>;

    /// Starts the one platform-owned build for a release. Repeating it for the same
    /// `release_id` must not start a second build.
    async fn dispatch_build(&self, req: &BuildDispatch) -> Result<(), SourceError>;

    /// The newest run for `release_id`, if the pipeline has started one.
    async fn find_build(&self, release_id: &str) -> Result<Option<BuildRun>, SourceError>;
}
