//! Client for the deployer routes on the management API.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_devbox_protocol::app_routes::{
    DEPLOYER_BUILT, DEPLOYER_DESIRED, DEPLOYER_OBSERVED, DEPLOYER_PREVIEW, DEPLOYER_PREVIEWS,
    DEPLOYER_PREVIEW_SOURCE, DEPLOYER_RELEASE_SOURCE,
};
use agent_devbox_protocol::{
    BuiltOutcome, DesiredPreviews, DesiredResponse, ObservedAck, ObservedReport, PreviewReport,
    SourceSnapshot, Target,
};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::registry::tail;

/// A whole project in base64 fits.
const MAX_RESPONSE_BYTES: usize = 24 * 1024 * 1024;
const MAX_TOKEN_BYTES: usize = 16 * 1024;

/// Reads a bearer token file. Never include the content in an error.
pub async fn read_token(path: &Path) -> Result<String> {
    let raw = tokio::fs::read(path)
        .await
        .with_context(|| format!("read token file {}", path.display()))?;
    if raw.len() > MAX_TOKEN_BYTES {
        bail!("token file {} is too large", path.display());
    }
    let text = String::from_utf8(raw)
        .map_err(|_| anyhow!("token file {} is not UTF-8", path.display()))?;
    let token = text.trim();
    if token.is_empty() || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("token file {} is empty or malformed", path.display());
    }
    Ok(token.to_string())
}

pub async fn read_bounded(mut resp: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    if resp.content_length().is_some_and(|n| n > max as u64) {
        bail!("response larger than {max} bytes");
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| anyhow!("read response: {}", e.without_url()))?
    {
        if body.len() + chunk.len() > max {
            bail!("response larger than {max} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The message of an error `Envelope`, if the body is one.
fn envelope_error(bytes: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let message = value.get("error")?.get("message")?.as_str()?;
    Some(tail(message, 300))
}

/// The `data` of the API's `Envelope`.
fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    #[derive(Deserialize)]
    struct Success<T> {
        data: T,
    }
    let success: Success<T> = serde_json::from_slice(bytes).context("unexpected response")?;
    Ok(success.data)
}

pub struct ApiClient {
    http: reqwest::Client,
    base: String,
    token_file: PathBuf,
    target: Target,
}

impl ApiClient {
    pub fn new(base: &str, token_file: PathBuf, target: Target) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static("agent-devbox-deployer"),
        );
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            token_file,
            target,
        })
    }

    fn url(&self, route: &str) -> String {
        format!(
            "{}{}",
            self.base,
            route.replace("{target}", self.target.as_str())
        )
    }

    async fn send(&self, req: reqwest::RequestBuilder, what: &str) -> Result<Vec<u8>> {
        // Re-read every time so a rotated token is picked up without a restart.
        let token = read_token(&self.token_file).await?;
        let resp = req
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| anyhow!("{what}: {}", e.without_url()))?;
        let status = resp.status();
        let body = read_bounded(resp, MAX_RESPONSE_BYTES)
            .await
            .with_context(|| format!("{what}: read response"))?;
        if !status.is_success() {
            let detail =
                envelope_error(&body).unwrap_or_else(|| tail(&String::from_utf8_lossy(&body), 300));
            bail!("{what}: API answered {status}: {detail}");
        }
        Ok(body)
    }

    pub async fn desired(&self) -> Result<DesiredResponse> {
        self.desired_since("", 0).await
    }

    /// The desired list, as soon as its cursor differs from `since` or after `wait` seconds.
    pub async fn desired_since(&self, since: &str, wait: u64) -> Result<DesiredResponse> {
        let query = [("since", since), ("wait", &wait.to_string())];
        let request = self.http.get(self.url(DEPLOYER_DESIRED)).query(&query);
        let body = self.send(request, "fetch desired").await?;
        let desired: DesiredResponse = decode(&body).context("fetch desired")?;
        if desired.target != self.target {
            bail!(
                "desired state is for {} but this deployer serves {}",
                desired.target.as_str(),
                self.target.as_str()
            );
        }
        Ok(desired)
    }

    async fn post<B: Serialize>(&self, route: &str, body: &B, what: &str) -> Result<Vec<u8>> {
        self.send(self.http.post(self.url(route)).json(body), what)
            .await
    }

    pub async fn post_built(&self, outcome: &BuiltOutcome) -> Result<()> {
        self.post(DEPLOYER_BUILT, outcome, "report built").await?;
        Ok(())
    }

    /// The previews to keep, as soon as they differ from `since` or after `wait` seconds.
    pub async fn previews(&self, since: &str, wait: u64) -> Result<DesiredPreviews> {
        let query = [("since", since), ("wait", &wait.to_string())];
        let request = self.http.get(self.url(DEPLOYER_PREVIEWS)).query(&query);
        decode(&self.send(request, "fetch previews").await?).context("fetch previews")
    }

    /// The files a preview must show now.
    pub async fn preview_source(&self, app_id: &str) -> Result<SourceSnapshot> {
        let route = DEPLOYER_PREVIEW_SOURCE.replace("{app_id}", app_id);
        let request = self.http.get(self.url(&route));
        decode(&self.send(request, "fetch files").await?).context("fetch files")
    }

    /// The files of a release this deployer builds itself.
    pub async fn release_source(&self, release_id: &str) -> Result<SourceSnapshot> {
        let route = DEPLOYER_RELEASE_SOURCE.replace("{release_id}", release_id);
        let request = self.http.get(self.url(&route));
        decode(&self.send(request, "fetch files").await?).context("fetch files")
    }

    pub async fn post_preview(&self, app_id: &str, report: &PreviewReport) -> Result<()> {
        let route = DEPLOYER_PREVIEW.replace("{app_id}", app_id);
        self.post(&route, report, "report a preview").await?;
        Ok(())
    }

    pub async fn post_observed(&self, report: &ObservedReport) -> Result<Option<ObservedAck>> {
        let body = self
            .post(DEPLOYER_OBSERVED, report, "report observed")
            .await?;
        Ok(decode(&body).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_envelopes() {
        let ack: ObservedAck = decode(br#"{"ok":true,"data":{"accepted":2,"stale":1}}"#).unwrap();
        assert_eq!(ack.accepted, 2);
        assert!(decode::<ObservedAck>(br#"{"accepted":3,"stale":0}"#).is_err());
        let error = br#"{"ok":false,"error":{"code":"unauthorized","message":"bad token"}}"#;
        assert!(decode::<ObservedAck>(error).is_err());
        assert_eq!(envelope_error(error).as_deref(), Some("bad token"));
    }

    #[tokio::test]
    async fn token_files_are_trimmed_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "abc.def\n").unwrap();
        assert_eq!(read_token(&path).await.unwrap(), "abc.def");
        std::fs::write(&path, "two words").unwrap();
        let err = read_token(&path).await.unwrap_err().to_string();
        assert!(!err.contains("two words"));
        std::fs::write(&path, "").unwrap();
        assert!(read_token(&path).await.is_err());
    }
}
