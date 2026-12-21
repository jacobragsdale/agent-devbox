//! Registry operations through `skopeo`. Nothing from an image is ever executed: the
//! deployer only moves manifests and blobs between an archive and registries.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::process::Command;

use crate::config::RegistrySettings;
use crate::manifests::{image_repository, is_image_digest};

#[async_trait]
pub trait Registry: Send + Sync {
    /// Pushes an OCI archive to `<registry>/<app_id>:r<release_number>` and returns the
    /// digest of the pushed manifest. Pushing the same archive again yields the same digest.
    async fn import_archive(
        &self,
        archive: &Path,
        app_id: &str,
        release_number: u32,
    ) -> Result<String>;

    /// Copies `<source>/<app_id>@<digest>` to `<registry>/<app_id>@<digest>` unchanged.
    async fn copy_by_digest(&self, app_id: &str, digest: &str) -> Result<()>;

    async fn has_digest(&self, app_id: &str, digest: &str) -> Result<bool>;
}

pub struct SkopeoRegistry {
    settings: RegistrySettings,
}

impl SkopeoRegistry {
    pub fn new(settings: RegistrySettings) -> Self {
        Self { settings }
    }

    pub fn import_args(
        &self,
        archive: &Path,
        digest_file: &Path,
        app_id: &str,
        release_number: u32,
    ) -> Result<Vec<OsString>> {
        // `oci-archive:<path>[:<ref>]` would misread a colon in the path as a reference.
        let archive = archive
            .to_str()
            .filter(|p| !p.contains(':'))
            .ok_or_else(|| anyhow!("archive path must be UTF-8 without ':'"))?;
        let s = &self.settings;
        // The registry must store the archive's own manifest: its digest was checked against
        // the layout before the push, and a converted manifest would not match it.
        let mut args: Vec<OsString> = vec![
            "copy".into(),
            "--retry-times".into(),
            "2".into(),
            "--preserve-digests".into(),
        ];
        args.push("--digestfile".into());
        args.push(digest_file.as_os_str().to_owned());
        if let Some(auth) = &s.authfile {
            args.push("--dest-authfile".into());
            args.push(auth.as_os_str().to_owned());
        }
        if s.insecure {
            args.push("--dest-tls-verify=false".into());
        }
        args.push(format!("oci-archive:{archive}").into());
        args.push(
            format!(
                "docker://{}:r{release_number}",
                image_repository(&s.registry, app_id)
            )
            .into(),
        );
        Ok(args)
    }

    pub fn copy_args(&self, app_id: &str, digest: &str) -> Result<Vec<OsString>> {
        let s = &self.settings;
        let source = s
            .source_registry
            .as_deref()
            .ok_or_else(|| anyhow!("--source-registry is not configured"))?;
        let mut args: Vec<OsString> = vec![
            "copy".into(),
            "--retry-times".into(),
            "2".into(),
            // A copy that would change the manifest digest fails instead of pushing.
            "--preserve-digests".into(),
        ];
        if let Some(auth) = &s.source_authfile {
            args.push("--src-authfile".into());
            args.push(auth.as_os_str().to_owned());
        }
        if s.source_insecure {
            args.push("--src-tls-verify=false".into());
        }
        if let Some(auth) = &s.authfile {
            args.push("--dest-authfile".into());
            args.push(auth.as_os_str().to_owned());
        }
        if s.insecure {
            args.push("--dest-tls-verify=false".into());
        }
        args.push(format!("docker://{}@{digest}", image_repository(source, app_id)).into());
        args.push(
            format!(
                "docker://{}@{digest}",
                image_repository(&s.registry, app_id)
            )
            .into(),
        );
        Ok(args)
    }

    pub fn inspect_args(&self, app_id: &str, digest: &str) -> Vec<OsString> {
        let s = &self.settings;
        let mut args: Vec<OsString> = vec![
            "inspect".into(),
            "--no-tags".into(),
            "--format".into(),
            "{{.Digest}}".into(),
        ];
        if let Some(auth) = &s.authfile {
            args.push("--authfile".into());
            args.push(auth.as_os_str().to_owned());
        }
        if s.insecure {
            args.push("--tls-verify=false".into());
        }
        args.push(
            format!(
                "docker://{}@{digest}",
                image_repository(&s.registry, app_id)
            )
            .into(),
        );
        args
    }

    async fn run(&self, args: Vec<OsString>) -> Result<SkopeoOutput> {
        let mut cmd = Command::new(&self.settings.skopeo_path);
        cmd.args(&args)
            // Large layers are staged in TMPDIR; keep them off the RAM-backed /tmp.
            .env("TMPDIR", &self.settings.work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = cmd
            .spawn()
            .with_context(|| format!("start {}", self.settings.skopeo_path.display()))?;
        let output = tokio::time::timeout(
            Duration::from_secs(self.settings.timeout_secs),
            child.wait_with_output(),
        )
        .await
        .map_err(|_| anyhow!("skopeo timed out after {}s", self.settings.timeout_secs))??;
        Ok(SkopeoOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: tail(&String::from_utf8_lossy(&output.stderr), 600),
        })
    }
}

struct SkopeoOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// Last `max` characters on one line, so registry errors stay bounded in logs and reports.
pub fn tail(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    let count = flat.chars().count();
    if count <= max {
        flat.to_string()
    } else {
        flat.chars().skip(count - max).collect()
    }
}

#[async_trait]
impl Registry for SkopeoRegistry {
    async fn import_archive(
        &self,
        archive: &Path,
        app_id: &str,
        release_number: u32,
    ) -> Result<String> {
        let scratch = tempfile::Builder::new()
            .prefix("skopeo-")
            .tempdir_in(&self.settings.work_dir)
            .context("create skopeo scratch directory")?;
        let digest_file = scratch.path().join("digest");
        let args = self.import_args(archive, &digest_file, app_id, release_number)?;
        let out = self.run(args).await?;
        if !out.success {
            bail!("skopeo copy to the registry failed: {}", out.stderr);
        }
        let digest = tokio::fs::read_to_string(&digest_file)
            .await
            .context("read skopeo digest file")?
            .trim()
            .to_string();
        if !is_image_digest(&digest) {
            bail!(
                "skopeo reported an unexpected digest {:?}",
                tail(&digest, 80)
            );
        }
        Ok(digest)
    }

    async fn copy_by_digest(&self, app_id: &str, digest: &str) -> Result<()> {
        let out = self.run(self.copy_args(app_id, digest)?).await?;
        if !out.success {
            bail!("skopeo copy by digest failed: {}", out.stderr);
        }
        Ok(())
    }

    async fn has_digest(&self, app_id: &str, digest: &str) -> Result<bool> {
        let out = self.run(self.inspect_args(app_id, digest)).await?;
        if !out.success {
            tracing::debug!(app_id, digest, stderr = %out.stderr, "digest not found in registry");
            return Ok(false);
        }
        Ok(out.stdout.trim() == digest)
    }
}

/// Records pushes and copies as planned actions. Lookups still reach the real registry.
pub struct DryRunRegistry {
    inner: Arc<dyn Registry>,
    planned: Arc<Mutex<Vec<Value>>>,
    assumed: Mutex<HashSet<(String, String)>>,
    assume_all: bool,
}

impl DryRunRegistry {
    pub fn new(inner: Arc<dyn Registry>, planned: Arc<Mutex<Vec<Value>>>) -> Self {
        Self {
            inner,
            planned,
            assumed: Mutex::new(HashSet::new()),
            assume_all: false,
        }
    }

    /// For a dry run without a registry: every image is assumed present, and the
    /// assumption is recorded as an `assume_image` action.
    pub fn assuming_images(mut self) -> Self {
        self.assume_all = true;
        self
    }

    fn record(&self, value: Value) {
        if let Ok(mut planned) = self.planned.lock() {
            planned.push(value);
        }
    }
}

#[async_trait]
impl Registry for DryRunRegistry {
    async fn import_archive(
        &self,
        archive: &Path,
        app_id: &str,
        release_number: u32,
    ) -> Result<String> {
        self.record(json!({
            "action": "import",
            "archive": archive.display().to_string(),
            "app_id": app_id,
            "tag": format!("r{release_number}"),
        }));
        bail!("dry run: nothing was pushed")
    }

    async fn copy_by_digest(&self, app_id: &str, digest: &str) -> Result<()> {
        self.record(json!({ "action": "copy_image", "app_id": app_id, "digest": digest }));
        if let Ok(mut assumed) = self.assumed.lock() {
            assumed.insert((app_id.to_string(), digest.to_string()));
        }
        Ok(())
    }

    async fn has_digest(&self, app_id: &str, digest: &str) -> Result<bool> {
        let assumed = self
            .assumed
            .lock()
            .map(|a| a.contains(&(app_id.to_string(), digest.to_string())))
            .unwrap_or(false);
        if assumed {
            return Ok(true);
        }
        if self.assume_all {
            self.record(json!({ "action": "assume_image", "app_id": app_id, "digest": digest }));
            if let Ok(mut assumed) = self.assumed.lock() {
                assumed.insert((app_id.to_string(), digest.to_string()));
            }
            return Ok(true);
        }
        match self.inner.has_digest(app_id, digest).await {
            Ok(found) => Ok(found),
            Err(e) => {
                tracing::warn!(error = %e, "dry run: registry lookup failed; assuming the image is absent");
                Ok(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn settings(skopeo: &str, work_dir: &Path) -> RegistrySettings {
        RegistrySettings {
            skopeo_path: PathBuf::from(skopeo),
            timeout_secs: 30,
            registry: "registry.example.com/apps".into(),
            authfile: Some(PathBuf::from("/run/secrets/registry/auth.json")),
            insecure: false,
            source_registry: Some("registry-dev.example.com/apps".into()),
            source_authfile: Some(PathBuf::from("/run/secrets/source/auth.json")),
            source_insecure: false,
            work_dir: work_dir.to_path_buf(),
        }
    }

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter().map(|a| a.into_string().unwrap()).collect()
    }

    const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn import_pushes_the_archive_to_a_tag_derived_from_the_app_id() {
        let reg = SkopeoRegistry::new(settings("skopeo", Path::new("/var/tmp/x")));
        let args = strings(
            reg.import_args(
                Path::new("/var/tmp/x/import-1/image.tar"),
                Path::new("/var/tmp/x/skopeo-1/digest"),
                "abc123def456",
                4,
            )
            .unwrap(),
        );
        assert_eq!(
            args,
            vec![
                "copy",
                "--retry-times",
                "2",
                "--preserve-digests",
                "--digestfile",
                "/var/tmp/x/skopeo-1/digest",
                "--dest-authfile",
                "/run/secrets/registry/auth.json",
                "oci-archive:/var/tmp/x/import-1/image.tar",
                "docker://registry.example.com/apps/abc123def456:r4",
            ]
        );
        assert!(reg
            .import_args(
                Path::new("/var/tmp/a:b/image.tar"),
                Path::new("/d"),
                "abc",
                1
            )
            .is_err());
    }

    #[test]
    fn insecure_flags_appear_only_when_asked() {
        let mut s = settings("skopeo", Path::new("/var/tmp/x"));
        s.insecure = true;
        s.authfile = None;
        let reg = SkopeoRegistry::new(s);
        let args = strings(
            reg.import_args(Path::new("/w/image.tar"), Path::new("/w/d"), "abc", 1)
                .unwrap(),
        );
        assert!(args.contains(&"--dest-tls-verify=false".to_string()));
        assert!(!args.iter().any(|a| a.contains("authfile")));
        let inspect = strings(reg.inspect_args("abc", DIGEST));
        assert!(inspect.contains(&"--tls-verify=false".to_string()));
        let copy = strings(reg.copy_args("abc", DIGEST).unwrap());
        assert!(copy.contains(&"--dest-tls-verify=false".to_string()));
        assert!(!copy.contains(&"--src-tls-verify=false".to_string()));
    }

    #[test]
    fn prod_copy_and_inspect_are_by_digest() {
        let reg = SkopeoRegistry::new(settings("skopeo", Path::new("/var/tmp/x")));
        let copy = strings(reg.copy_args("abc", DIGEST).unwrap());
        assert_eq!(
            copy,
            vec![
                "copy",
                "--retry-times",
                "2",
                "--preserve-digests",
                "--src-authfile",
                "/run/secrets/source/auth.json",
                "--dest-authfile",
                "/run/secrets/registry/auth.json",
                &format!("docker://registry-dev.example.com/apps/abc@{DIGEST}"),
                &format!("docker://registry.example.com/apps/abc@{DIGEST}"),
            ]
        );
        let inspect = strings(reg.inspect_args("abc", DIGEST));
        assert_eq!(
            inspect,
            vec![
                "inspect",
                "--no-tags",
                "--format",
                "{{.Digest}}",
                "--authfile",
                "/run/secrets/registry/auth.json",
                &format!("docker://registry.example.com/apps/abc@{DIGEST}"),
            ]
        );
        let mut no_source = settings("skopeo", Path::new("/var/tmp/x"));
        no_source.source_registry = None;
        assert!(SkopeoRegistry::new(no_source)
            .copy_args("abc", DIGEST)
            .is_err());
    }

    /// Runs a stand-in `skopeo` script so the process handling (digest file, exit status,
    /// TMPDIR) is exercised without a registry.
    #[cfg(unix)]
    #[tokio::test]
    async fn runs_skopeo_and_reads_the_digest_file() {
        use std::os::unix::fs::PermissionsExt;
        let work = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let script = bin.path().join("fake-skopeo");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 case \"$1\" in\n\
                 copy) while [ $# -gt 0 ]; do if [ \"$1\" = --digestfile ]; then printf '%s\\n' {DIGEST} > \"$2\"; fi; shift; done; exit 0;;\n\
                 inspect) printf '%s\\n' {DIGEST}; exit 0;;\n\
                 esac\nexit 3\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let archive = work.path().join("image.tar");
        std::fs::write(&archive, b"oci").unwrap();

        let reg = SkopeoRegistry::new(settings(script.to_str().unwrap(), work.path()));
        assert_eq!(
            reg.import_archive(&archive, "abc", 1).await.unwrap(),
            DIGEST
        );
        assert!(reg.has_digest("abc", DIGEST).await.unwrap());
        let other = format!("sha256:{}", "b".repeat(64));
        assert!(!reg.has_digest("abc", &other).await.unwrap());
        // The scratch directory for the digest file is removed after use.
        assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 1);
    }
}
