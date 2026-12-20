use std::collections::HashMap;
use std::sync::Arc;

use agent_devbox_protocol::sha256_prefixed;
use async_trait::async_trait;
use bytes::Bytes;
use thiserror::Error;
use tokio::sync::RwLock;

#[derive(Debug, Error)]
pub enum SkillError {
    #[error("skill `{0}` not found")]
    NotFound(String),
    #[error("skill `{id}` digest mismatch: expected {expected}, got {actual}")]
    DigestMismatch {
        id: String,
        expected: String,
        actual: String,
    },
    #[error("skill fetch failed: {0}")]
    Fetch(String),
}

/// Optional upstream fetcher used when a digest-pinned skill archive is not yet cached.
#[async_trait]
pub trait SkillFetcher: Send + Sync {
    async fn fetch_skill_zip(&self, skill_id: &str, digest: &str) -> Result<Bytes, SkillError>;
}

/// HTTP fetcher targeting `agent-plugins` with workload identity.
///
/// PORT: Authenticate to `agent-plugins` using `Auth__Machines` / `Auth__WorkloadReaders`
/// (projected Azure Workload Identity JWT or configured machine credential).
pub struct AgentPluginsHttpFetcher {
    base_url: String,
    client: reqwest::Client,
    token_file: Option<std::path::PathBuf>,
}

impl AgentPluginsHttpFetcher {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("HTTP client"),
            token_file: None,
        }
    }
    pub fn with_token_file(mut self, file: Option<std::path::PathBuf>) -> Self {
        self.token_file = file;
        self
    }

    async fn get(&self, url: &str) -> Result<reqwest::Response, SkillError> {
        let mut request = self.client.get(url);
        if let Some(file) = &self.token_file {
            let token = tokio::fs::read_to_string(file)
                .await
                .map_err(|_| SkillError::Fetch("cannot read workload token".into()))?;
            if token.trim().is_empty() {
                return Err(SkillError::Fetch("empty workload token".into()));
            }
            request = request.bearer_auth(token.trim());
        }
        request
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| match e.status() {
                Some(reqwest::StatusCode::NOT_FOUND) => SkillError::NotFound(url.into()),
                _ => SkillError::Fetch(e.to_string()),
            })
    }
}

#[derive(serde::Deserialize)]
struct Package {
    versions: Vec<Version>,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Version {
    version: String,
    archive_digest: String,
    yanked: bool,
    purged: bool,
}

#[async_trait]
impl SkillFetcher for AgentPluginsHttpFetcher {
    async fn fetch_skill_zip(&self, skill_id: &str, digest: &str) -> Result<Bytes, SkillError> {
        let url = format!("{}/api/v2/packages/{skill_id}", self.base_url);
        let package = self
            .get(&url)
            .await?
            .json::<Package>()
            .await
            .map_err(|e| SkillError::Fetch(e.to_string()))?;
        let version = package
            .versions
            .into_iter()
            .find(|v| {
                !v.yanked
                    && !v.purged
                    && v.archive_digest
                        .strip_prefix("sha256:")
                        .unwrap_or(&v.archive_digest)
                        == digest.trim_start_matches("sha256:")
            })
            .ok_or_else(|| SkillError::NotFound(skill_id.into()))?;
        let mut archive = url::Url::parse(&url).map_err(|e| SkillError::Fetch(e.to_string()))?;
        archive
            .path_segments_mut()
            .map_err(|_| SkillError::Fetch("invalid package URL".into()))?
            .extend(["versions", &version.version, "archive"]);
        let mut response = self.get(archive.as_str()).await?;
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| SkillError::Fetch(e.to_string()))?
        {
            if data.len() + chunk.len() > 64 * 1024 * 1024 {
                return Err(SkillError::Fetch("oversized archive".into()));
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data.into())
    }
}

/// Server-side cache of verified, digest-pinned `agent-plugins` skill zip archives.
/// Pods never hold `agent-plugins` credentials; `pod-init` pulls archives through `api`.
#[derive(Clone, Default)]
pub struct SkillCache {
    entries: Arc<RwLock<HashMap<(String, String), Bytes>>>,
    fetcher: Option<Arc<dyn SkillFetcher>>,
}

impl SkillCache {
    pub fn new(fetcher: Option<Arc<dyn SkillFetcher>>) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            fetcher,
        }
    }

    /// Inserts a zip archive after verifying its SHA-256 digest matches `expected_digest`.
    pub async fn put_verified(
        &self,
        skill_id: &str,
        expected_digest: &str,
        zip_bytes: Bytes,
    ) -> Result<(), SkillError> {
        verify_digest(skill_id, expected_digest, &zip_bytes)?;
        let mut entries = self.entries.write().await;
        entries.insert(
            (skill_id.to_string(), expected_digest.to_string()),
            zip_bytes,
        );
        Ok(())
    }

    /// Inserts a zip archive and returns its computed `sha256:<hex>` digest (test/fixture helper).
    pub async fn insert_fixture(&self, skill_id: &str, zip_bytes: Bytes) -> String {
        let digest = sha256_prefixed(&zip_bytes);
        let mut entries = self.entries.write().await;
        entries.insert((skill_id.to_string(), digest.clone()), zip_bytes);
        digest
    }

    /// Retrieves a skill zip archive, verifying its digest before serving.
    pub async fn get(&self, skill_id: &str, expected_digest: &str) -> Result<Bytes, SkillError> {
        let key = (skill_id.to_string(), expected_digest.to_string());
        if let Some(bytes) = self.entries.read().await.get(&key).cloned() {
            verify_digest(skill_id, expected_digest, &bytes)?;
            return Ok(bytes);
        }

        let Some(fetcher) = &self.fetcher else {
            return Err(SkillError::NotFound(skill_id.to_string()));
        };
        let bytes = fetcher.fetch_skill_zip(skill_id, expected_digest).await?;
        verify_digest(skill_id, expected_digest, &bytes)?;
        self.entries.write().await.insert(key, bytes.clone());
        Ok(bytes)
    }
}

fn verify_digest(skill_id: &str, expected_digest: &str, bytes: &[u8]) -> Result<(), SkillError> {
    let actual = sha256_prefixed(bytes);
    if actual != expected_digest {
        return Err(SkillError::DigestMismatch {
            id: skill_id.to_string(),
            expected: expected_digest.to_string(),
            actual,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sends_rotated_workload_token_and_caches_only_verified_bytes() {
        use axum::{http::HeaderMap, routing::get, Json, Router};
        let digest = sha256_prefixed(b"ok");
        let temp = tempfile::NamedTempFile::new().unwrap();
        let path = temp.path().to_owned();
        std::fs::write(&path, "first\n").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fetcher =
            AgentPluginsHttpFetcher::new(format!("http://{}", listener.local_addr().unwrap()))
                .with_token_file(Some(path.clone()));
        let app = Router::new()
            .route(
                "/api/v2/packages/official/test",
                get(|| async {
                    Json(serde_json::json!({"versions":[{
                        "version":"1.0.0", "archiveDigest":sha256_prefixed(b"ok"),
                        "yanked":false, "purged":false
                    }]}))
                }),
            )
            .route(
                "/api/v2/packages/official/test/versions/1.0.0/archive",
                get(|headers: HeaderMap| async move {
                    match headers["authorization"].to_str().unwrap() {
                        "Bearer first" | "Bearer next" => "ok",
                        "Bearer corrupt" => "bad",
                        _ => panic!("unexpected auth"),
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(
            fetcher
                .fetch_skill_zip("official/test", &digest)
                .await
                .unwrap(),
            "ok"
        );
        std::fs::write(&path, "corrupt").unwrap();
        let cache = SkillCache::new(Some(Arc::new(fetcher)));
        assert!(matches!(
            cache.get("official/test", &digest).await,
            Err(SkillError::DigestMismatch { .. })
        ));
        std::fs::write(&path, "next").unwrap();
        assert_eq!(cache.get("official/test", &digest).await.unwrap(), "ok");
        drop(temp);
        assert_eq!(cache.get("official/test", &digest).await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn verifies_digest_on_insert_and_get() {
        let cache = SkillCache::new(None);
        let payload = Bytes::from_static(b"fake-zip-bytes");
        let good_digest = sha256_prefixed(&payload);
        let bad_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

        let err = cache
            .put_verified("official/test", bad_digest, payload.clone())
            .await
            .unwrap_err();
        assert!(matches!(err, SkillError::DigestMismatch { .. }));

        cache
            .put_verified("official/test", &good_digest, payload.clone())
            .await
            .unwrap();
        let got = cache.get("official/test", &good_digest).await.unwrap();
        assert_eq!(got, payload);
    }
}
