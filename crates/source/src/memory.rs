use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use agent_devbox_protocol::stamps;
use async_trait::async_trait;
use sha1::{Digest, Sha1};

use crate::host::*;

#[derive(Debug, Clone)]
struct StoredCommit {
    info: CommitInfo,
    tree: Vec<(TreeEntry, Arc<Vec<u8>>)>,
}

#[derive(Debug, Default)]
struct Repo {
    meta: Option<RepoRef>,
    commits: HashMap<String, StoredCommit>,
    refs: HashMap<String, String>,
}

#[derive(Debug, Default)]
struct Inner {
    next_repo_id: u64,
    next_run_id: u64,
    repos: BTreeMap<u64, Repo>,
    dispatches: Vec<BuildDispatch>,
    runs: HashMap<String, BuildRun>,
    advance_calls: u64,
    commit_calls: u64,
}

/// In-memory [`SourceHost`] for tests. Clones share state, so a test can drop the server,
/// build a new one over the same host and check what a retry does.
#[derive(Debug, Clone, Default)]
pub struct MemoryHost {
    inner: Arc<Mutex<Inner>>,
}

fn sha1_hex(bytes: &[u8]) -> String {
    hex::encode(Sha1::digest(bytes))
}

/// Git's blob ID: SHA-1 of `blob <len>\0<content>`.
pub fn git_blob_id(content: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", content.len()).as_bytes());
    h.update(content);
    hex::encode(h.finalize())
}

impl MemoryHost {
    pub fn new() -> Self {
        Self::default()
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    /// Builds dispatched so far, oldest first.
    pub fn dispatches(&self) -> Vec<BuildDispatch> {
        self.with(|i| i.dispatches.clone())
    }

    /// Moves the simulated run for `release_id` to `state`.
    pub fn set_build_state(&self, release_id: &str, state: BuildRunState) {
        self.with(|i| {
            if let Some(run) = i.runs.get_mut(release_id) {
                run.state = state;
            }
        });
    }

    /// Sets why the simulated run for `release_id` failed, as `find_build` reports it.
    pub fn set_build_message(&self, release_id: &str, message: Option<&str>) {
        self.with(|i| {
            if let Some(run) = i.runs.get_mut(release_id) {
                run.message = message.map(str::to_string);
            }
        });
    }

    /// Number of `create_commit` and `advance_ref` calls, for retry assertions.
    pub fn call_counts(&self) -> (u64, u64) {
        self.with(|i| (i.commit_calls, i.advance_calls))
    }

    /// Number of distinct commits stored for a repository.
    pub fn commit_count(&self, repo_id: u64) -> usize {
        self.with(|i| i.repos.get(&repo_id).map_or(0, |r| r.commits.len()))
    }

    /// Forgets a repository's stamps and every other host-side record of the app, to
    /// simulate a repository that was never stamped.
    pub fn clear_properties(&self, repo_id: u64) {
        self.with(|i| {
            if let Some(meta) = i.repos.get_mut(&repo_id).and_then(|r| r.meta.as_mut()) {
                meta.properties.clear();
            }
        });
    }
}

fn repo_mut(inner: &mut Inner, repo_id: u64) -> Result<&mut Repo, SourceError> {
    inner
        .repos
        .get_mut(&repo_id)
        .ok_or_else(|| SourceError::NotFound(format!("repository {repo_id}")))
}

#[async_trait]
impl SourceHost for MemoryHost {
    fn kind(&self) -> &'static str {
        "memory"
    }

    async fn provision_repo(&self, req: &ProvisionRepo) -> Result<RepoRef, SourceError> {
        self.with(|i| {
            for repo in i.repos.values() {
                if let Some(meta) = &repo.meta {
                    if meta.properties.get(stamps::REPO_APP_ID) == Some(&req.app_id) {
                        return Ok(meta.clone());
                    }
                }
            }
            i.next_repo_id += 1;
            let id = 1000 + i.next_repo_id;
            let mut properties = BTreeMap::new();
            properties.insert(stamps::REPO_APP_ID.to_string(), req.app_id.clone());
            properties.insert(stamps::REPO_SLUG.to_string(), req.slug.clone());
            let meta = RepoRef {
                id,
                full_name: format!("contoso-apps/app-{}", req.app_id),
                private: true,
                actions_enabled: false,
                properties,
            };
            i.repos.insert(
                id,
                Repo {
                    meta: Some(meta.clone()),
                    ..Repo::default()
                },
            );
            Ok(meta)
        })
    }

    async fn get_repo(&self, repo_id: u64) -> Result<Option<RepoRef>, SourceError> {
        Ok(self.with(|i| i.repos.get(&repo_id).and_then(|r| r.meta.clone())))
    }

    async fn stamp_repo(
        &self,
        repo_id: u64,
        properties: &BTreeMap<String, String>,
    ) -> Result<(), SourceError> {
        self.with(|i| {
            let repo = repo_mut(i, repo_id)?;
            if let Some(meta) = repo.meta.as_mut() {
                for (k, v) in properties {
                    meta.properties.insert(k.clone(), v.clone());
                }
            }
            Ok(())
        })
    }

    async fn list_app_repos(&self) -> Result<Vec<RepoRef>, SourceError> {
        Ok(self.with(|i| {
            i.repos
                .values()
                .filter_map(|r| r.meta.clone())
                .filter(|m| m.properties.contains_key(stamps::REPO_APP_ID))
                .collect()
        }))
    }

    async fn read_ref(&self, repo_id: u64, branch: &str) -> Result<Option<String>, SourceError> {
        self.with(|i| Ok(repo_mut(i, repo_id)?.refs.get(branch).cloned()))
    }

    async fn create_commit(&self, repo_id: u64, spec: &CommitSpec) -> Result<String, SourceError> {
        self.with(|i| {
            i.commit_calls += 1;
            let repo = repo_mut(i, repo_id)?;
            if let Some(parent) = &spec.parent {
                if !repo.commits.contains_key(parent) {
                    return Err(SourceError::NotFound(format!("parent commit {parent}")));
                }
            }
            let mut tree: Vec<(TreeEntry, Arc<Vec<u8>>)> = match &spec.tree {
                TreeSource::Files(files) => files
                    .iter()
                    .map(|f| {
                        (
                            TreeEntry {
                                path: f.path.clone(),
                                executable: f.executable,
                                blob_id: git_blob_id(&f.content),
                                size: f.content.len() as u64,
                            },
                            Arc::new(f.content.clone()),
                        )
                    })
                    .collect(),
                TreeSource::CopyOf(commit) => repo
                    .commits
                    .get(commit)
                    .ok_or_else(|| SourceError::NotFound(format!("commit {commit}")))?
                    .tree
                    .clone(),
            };
            tree.sort_by(|a, b| a.0.path.cmp(&b.0.path));
            for pair in tree.windows(2) {
                if pair[0].0.path == pair[1].0.path {
                    return Err(SourceError::Invalid(format!(
                        "duplicate path `{}`",
                        pair[0].0.path
                    )));
                }
            }
            let timestamp = spec.timestamp.timestamp();
            let mut canonical = String::new();
            for (entry, _) in &tree {
                let mode = if entry.executable { "100755" } else { "100644" };
                canonical.push_str(&format!("{mode} {} {}\n", entry.blob_id, entry.path));
            }
            let tree_id = sha1_hex(canonical.as_bytes());
            let commit_text = format!(
                "tree {tree_id}\nparent {}\nauthor {} <{}> {timestamp} +0000\n\n{}",
                spec.parent.as_deref().unwrap_or(""),
                spec.author.name,
                spec.author.email,
                spec.message
            );
            let id = sha1_hex(commit_text.as_bytes());
            repo.commits
                .entry(id.clone())
                .or_insert_with(|| StoredCommit {
                    info: CommitInfo {
                        id: id.clone(),
                        parent: spec.parent.clone(),
                        message: spec.message.clone(),
                        author: spec.author.clone(),
                        timestamp: chrono::DateTime::from_timestamp(timestamp, 0)
                            .unwrap_or(spec.timestamp),
                    },
                    tree,
                });
            Ok(id)
        })
    }

    async fn advance_ref(
        &self,
        repo_id: u64,
        branch: &str,
        expected_old: Option<&str>,
        new: &str,
    ) -> Result<RefAdvance, SourceError> {
        self.with(|i| {
            i.advance_calls += 1;
            let repo = repo_mut(i, repo_id)?;
            if !repo.commits.contains_key(new) {
                return Err(SourceError::NotFound(format!("commit {new}")));
            }
            let actual = repo.refs.get(branch).cloned();
            if actual.as_deref() == Some(new) {
                return Ok(RefAdvance::AlreadyAt);
            }
            if actual.as_deref() != expected_old {
                return Ok(RefAdvance::Conflict { actual });
            }
            // Same rule as Git hosts without force: a branch only moves to a descendant.
            if let Some(old) = expected_old {
                let mut cursor = Some(new.to_string());
                let mut descends = false;
                while let Some(id) = cursor {
                    if id == old {
                        descends = true;
                        break;
                    }
                    cursor = repo.commits.get(&id).and_then(|c| c.info.parent.clone());
                }
                if !descends {
                    return Err(SourceError::Denied(format!(
                        "moving `{branch}` to {new} is not a fast-forward"
                    )));
                }
            }
            repo.refs.insert(branch.to_string(), new.to_string());
            Ok(RefAdvance::Advanced)
        })
    }

    async fn read_tree(&self, repo_id: u64, commit: &str) -> Result<Vec<TreeEntry>, SourceError> {
        self.with(|i| {
            let repo = repo_mut(i, repo_id)?;
            let stored = repo
                .commits
                .get(commit)
                .ok_or_else(|| SourceError::NotFound(format!("commit {commit}")))?;
            Ok(stored.tree.iter().map(|(e, _)| e.clone()).collect())
        })
    }

    async fn read_file(
        &self,
        repo_id: u64,
        commit: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, SourceError> {
        self.with(|i| {
            let repo = repo_mut(i, repo_id)?;
            let stored = repo
                .commits
                .get(commit)
                .ok_or_else(|| SourceError::NotFound(format!("commit {commit}")))?;
            Ok(stored
                .tree
                .iter()
                .find(|(e, _)| e.path == path)
                .map(|(_, bytes)| bytes.as_ref().clone()))
        })
    }

    async fn list_commits(
        &self,
        repo_id: u64,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<CommitInfo>, SourceError> {
        self.with(|i| {
            let repo = repo_mut(i, repo_id)?;
            let mut out = Vec::new();
            let mut cursor = repo.refs.get(branch).cloned();
            while let Some(id) = cursor {
                if out.len() >= limit {
                    break;
                }
                let Some(stored) = repo.commits.get(&id) else {
                    break;
                };
                out.push(stored.info.clone());
                cursor = stored.info.parent.clone();
            }
            Ok(out)
        })
    }

    async fn dispatch_build(&self, req: &BuildDispatch) -> Result<(), SourceError> {
        self.with(|i| {
            if i.runs.contains_key(&req.release_id) {
                return Ok(());
            }
            repo_mut(i, req.repo_id)?;
            i.next_run_id += 1;
            let run_id = 9000 + i.next_run_id;
            i.dispatches.push(req.clone());
            i.runs.insert(
                req.release_id.clone(),
                BuildRun {
                    release_id: req.release_id.clone(),
                    run_id,
                    run_attempt: 1,
                    state: BuildRunState::Queued,
                    artifact_name: format!("image-{}", req.release_id),
                    pipeline_commit: "0".repeat(40),
                    url: format!("https://source.example.com/runs/{run_id}"),
                    message: None,
                },
            );
            Ok(())
        })
    }

    async fn find_build(&self, release_id: &str) -> Result<Option<BuildRun>, SourceError> {
        Ok(self.with(|i| i.runs.get(release_id).cloned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn spec(parent: Option<String>, body: &str) -> CommitSpec {
        CommitSpec {
            parent,
            tree: TreeSource::Files(vec![CommitFile {
                path: "README.md".into(),
                executable: false,
                content: body.as_bytes().to_vec(),
            }]),
            author: Signature {
                name: "Bob".into(),
                email: "bob@contoso.com".into(),
            },
            timestamp: chrono::Utc
                .with_ymd_and_hms(2026, 12, 20, 12, 0, 0)
                .unwrap(),
            message: "save".into(),
        }
    }

    #[tokio::test]
    async fn same_spec_is_one_commit_and_refs_never_force() {
        let host = MemoryHost::new();
        let repo = host
            .provision_repo(&ProvisionRepo {
                app_id: "abc123abc123".into(),
                slug: "milestones".into(),
                description: String::new(),
            })
            .await
            .unwrap();
        let again = host
            .provision_repo(&ProvisionRepo {
                app_id: "abc123abc123".into(),
                slug: "other".into(),
                description: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(repo.id, again.id);
        assert!(repo.private && !repo.actions_enabled);

        let first = host
            .create_commit(repo.id, &spec(None, "one"))
            .await
            .unwrap();
        let retry = host
            .create_commit(repo.id, &spec(None, "one"))
            .await
            .unwrap();
        assert_eq!(first, retry);
        assert_eq!(host.commit_count(repo.id), 1);

        assert_eq!(
            host.advance_ref(repo.id, "draft", None, &first)
                .await
                .unwrap(),
            RefAdvance::Advanced
        );
        assert_eq!(
            host.advance_ref(repo.id, "draft", None, &first)
                .await
                .unwrap(),
            RefAdvance::AlreadyAt
        );

        let second = host
            .create_commit(repo.id, &spec(Some(first.clone()), "two"))
            .await
            .unwrap();
        let stray = host
            .create_commit(repo.id, &spec(Some(first.clone()), "stray"))
            .await
            .unwrap();
        assert_eq!(
            host.advance_ref(repo.id, "draft", Some(&first), &second)
                .await
                .unwrap(),
            RefAdvance::Advanced
        );
        assert_eq!(
            host.advance_ref(repo.id, "draft", Some(&first), &stray)
                .await
                .unwrap(),
            RefAdvance::Conflict {
                actual: Some(second.clone())
            }
        );
        let log = host.list_commits(repo.id, "draft", 10).await.unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].id, second);
        assert_eq!(
            host.read_file(repo.id, &second, "README.md").await.unwrap(),
            Some(b"two".to_vec())
        );
    }

    #[tokio::test]
    async fn a_test_sets_why_a_build_failed() {
        let host = MemoryHost::new();
        let repo = host
            .provision_repo(&ProvisionRepo {
                app_id: "abc123abc124".into(),
                slug: "builds".into(),
                description: String::new(),
            })
            .await
            .unwrap();
        host.dispatch_build(&BuildDispatch {
            release_id: "rel-1".into(),
            app_id: "abc123abc124".into(),
            repo_id: repo.id,
            source_commit: "a".repeat(40),
            template_version: "1".into(),
        })
        .await
        .unwrap();
        assert_eq!(
            host.find_build("rel-1").await.unwrap().unwrap().message,
            None
        );
        host.set_build_state("rel-1", BuildRunState::Failed);
        host.set_build_message("rel-1", Some("typecheck: target typecheck failed"));
        let run = host.find_build("rel-1").await.unwrap().unwrap();
        assert_eq!(run.state, BuildRunState::Failed);
        assert_eq!(
            run.message.as_deref(),
            Some("typecheck: target typecheck failed")
        );
        host.set_build_message("rel-1", None);
        assert_eq!(
            host.find_build("rel-1").await.unwrap().unwrap().message,
            None
        );
    }
}
