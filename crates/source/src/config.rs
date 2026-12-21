use std::path::PathBuf;
use std::sync::Arc;

use crate::github::GitHubHost;
use crate::host::{SourceError, SourceHost};
use crate::local::LocalHost;
use crate::memory::MemoryHost;

/// Which source host the control plane talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceConfig {
    /// Lost on restart. Tests and `--dev-auth` demos only.
    Memory,
    /// Bare Git repositories and build requests under one directory. The home lab.
    Local {
        dir: PathBuf,
        /// Optional program started for each dispatched build. It receives the build
        /// request path as its only argument.
        build_command: Option<PathBuf>,
    },
    GitHub(GitHubConfig),
}

/// PORT: every value here is filled in the work copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubConfig {
    /// `https://api.github.com`, or the GHE.com data-residency API host.
    pub api_url: String,
    /// The organization that holds application repositories and nothing else.
    pub org: String,
    /// GitHub App that creates repositories and writes custom properties.
    pub provisioning_app_id: String,
    pub provisioning_key_path: PathBuf,
    /// GitHub App that reads and writes contents. It has no Workflows permission.
    pub content_app_id: String,
    pub content_key_path: PathBuf,
    /// `owner/name` of the platform repository that owns the one build workflow.
    pub pipeline_repo: String,
    /// Workflow file name, such as `app-release.yml`.
    pub pipeline_workflow: String,
    /// Branch or tag the workflow is dispatched on.
    pub pipeline_ref: String,
}

/// Opens the configured host. The local host checks that `git` runs; the GitHub host
/// loads and test-signs both App keys. Neither contacts the network here.
pub async fn build_host(config: &SourceConfig) -> Result<Arc<dyn SourceHost>, SourceError> {
    match config {
        SourceConfig::Memory => Ok(Arc::new(MemoryHost::new())),
        SourceConfig::Local { dir, build_command } => {
            let (dir, build_command) = (dir.clone(), build_command.clone());
            let host = tokio::task::spawn_blocking(move || LocalHost::open(dir, build_command))
                .await
                .map_err(|e| SourceError::Unavailable(format!("opening the local host: {e}")))??;
            Ok(Arc::new(host))
        }
        SourceConfig::GitHub(github) => Ok(Arc::new(GitHubHost::new(github.clone())?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn builds_memory_and_local_hosts_and_refuses_a_missing_key() {
        assert_eq!(
            build_host(&SourceConfig::Memory).await.unwrap().kind(),
            "memory"
        );
        if crate::local::tests_support::git_available() {
            let dir = tempfile::tempdir().unwrap();
            let host = build_host(&SourceConfig::Local {
                dir: dir.path().join("lab"),
                build_command: None,
            })
            .await
            .unwrap();
            assert_eq!(host.kind(), "local");
        }
        let missing = SourceConfig::GitHub(GitHubConfig {
            api_url: "https://api.github.example.com".into(),
            org: "contoso-apps".into(),
            provisioning_app_id: "1".into(),
            provisioning_key_path: "/nonexistent/provisioning.pem".into(),
            content_app_id: "2".into(),
            content_key_path: "/nonexistent/content.pem".into(),
            pipeline_repo: "contoso-platform/app-pipeline".into(),
            pipeline_workflow: "app-release.yml".into(),
            pipeline_ref: "main".into(),
        });
        assert!(matches!(
            build_host(&missing).await,
            Err(SourceError::Invalid(_))
        ));
    }
}
