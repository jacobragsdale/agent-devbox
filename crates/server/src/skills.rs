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

/// Stub HTTP fetcher targeting `agent-plugins` with workload identity.
///
/// PORT: Authenticate to `agent-plugins` using `Auth__Machines` / `Auth__WorkloadReaders`
/// (projected Azure Workload Identity JWT or configured machine credential).
pub struct AgentPluginsHttpFetcher {
    base_url: String,
    client: reqwest::Client,
}

impl AgentPluginsHttpFetcher {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl SkillFetcher for AgentPluginsHttpFetcher {
    async fn fetch_skill_zip(&self, skill_id: &str, digest: &str) -> Result<Bytes, SkillError> {
        let url = format!("{}/api/v1/skills/{skill_id}/archive", self.base_url);
        let resp = self
            .client
            .get(&url)
            .query(&[("digest", digest)])
            // PORT: Attach Authorization: Bearer <workload-identity-jwt> for Auth__Machines.
            .send()
            .await
            .map_err(|e| SkillError::Fetch(e.to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(SkillError::NotFound(skill_id.to_string()));
        }
        if !resp.status().is_success() {
            return Err(SkillError::Fetch(format!(
                "upstream returned HTTP {}",
                resp.status()
            )));
        }
        resp.bytes()
            .await
            .map_err(|e| SkillError::Fetch(e.to_string()))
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
