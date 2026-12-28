//! Registry operations through `skopeo`. Nothing from an image is ever executed: the
//! deployer only moves manifests and blobs between an archive and registries.

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use tokio::process::Command;

use crate::config::RegistrySettings;
use crate::manifests::{image_ref, image_repository, is_image_digest};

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

    /// Downloads the image `reference` into the new OCI layout directory `dir`.
    async fn pull(&self, reference: &str, dir: &Path) -> Result<()>;

    /// Copies `<source>/<app_id>@<digest>` to `<registry>/<app_id>@<digest>` unchanged.
    async fn copy_by_digest(&self, app_id: &str, digest: &str) -> Result<()>;

    /// Whether the target registry holds the digest. `false` only when the registry said so:
    /// an unreachable registry or a refused login is an error, never "missing".
    async fn has_digest(&self, app_id: &str, digest: &str) -> Result<bool>;
}

/// The registry must store the archive's own manifest: a copy that would change its digest
/// fails instead of pushing.
const COPY: [&str; 4] = ["copy", "--retry-times", "2", "--preserve-digests"];

fn push_flags(prefix: &str, authfile: Option<&Path>, insecure: bool, args: &mut Vec<OsString>) {
    if let Some(authfile) = authfile {
        args.push(format!("{prefix}authfile").into());
        args.push(authfile.as_os_str().to_owned());
    }
    if insecure {
        args.push(format!("{prefix}tls-verify=false").into());
    }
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
        let mut args = COPY.map(OsString::from).to_vec();
        args.push("--digestfile".into());
        args.push(digest_file.as_os_str().to_owned());
        self.target_flags("--dest-", &mut args);
        args.push(format!("oci-archive:{archive}").into());
        let repository = image_repository(&self.settings.registry, app_id);
        args.push(format!("docker://{repository}:r{release_number}").into());
        Ok(args)
    }

    /// The runtime image is read with the target registry's own credentials.
    pub fn pull_args(&self, reference: &str, dir: &Path) -> Result<Vec<OsString>> {
        let dir = dir
            .to_str()
            .filter(|p| !p.contains(':'))
            .ok_or_else(|| anyhow!("image directory must be UTF-8 without ':'"))?;
        let mut args = ["copy", "--retry-times", "2"].map(OsString::from).to_vec();
        self.target_flags("--src-", &mut args);
        args.push(format!("docker://{reference}").into());
        args.push(format!("oci:{dir}").into());
        Ok(args)
    }

    pub fn copy_args(&self, app_id: &str, digest: &str) -> Result<Vec<OsString>> {
        let s = &self.settings;
        let source = s
            .source_registry
            .as_deref()
            .ok_or_else(|| anyhow!("--source-registry is not configured"))?;
        let mut args = COPY.map(OsString::from).to_vec();
        push_flags(
            "--src-",
            s.source_authfile.as_deref(),
            s.source_insecure,
            &mut args,
        );
        self.target_flags("--dest-", &mut args);
        for registry in [source, s.registry.as_str()] {
            args.push(format!("docker://{}", image_ref(registry, app_id, digest)).into());
        }
        Ok(args)
    }

    pub fn inspect_args(&self, app_id: &str, digest: &str) -> Vec<OsString> {
        let mut args = ["inspect", "--no-tags", "--format", "{{.Digest}}"]
            .map(OsString::from)
            .to_vec();
        self.target_flags("--", &mut args);
        args.push(
            format!(
                "docker://{}",
                image_ref(&self.settings.registry, app_id, digest)
            )
            .into(),
        );
        args
    }

    fn target_flags(&self, prefix: &str, args: &mut Vec<OsString>) {
        let s = &self.settings;
        push_flags(prefix, s.authfile.as_deref(), s.insecure, args);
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

/// How `skopeo inspect` reports that a registry has no such manifest or repository: the
/// registry API's `MANIFEST_UNKNOWN` and `NAME_UNKNOWN` errors.
const NOT_FOUND: &[&str] = &[
    "manifest unknown",
    "name unknown",
    "repository name not known",
];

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

    async fn pull(&self, reference: &str, dir: &Path) -> Result<()> {
        let out = self.run(self.pull_args(reference, dir)?).await?;
        if !out.success {
            bail!("skopeo could not fetch {reference}: {}", out.stderr);
        }
        Ok(())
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
        if out.success {
            return Ok(out.stdout.trim() == digest);
        }
        let stderr = out.stderr.to_ascii_lowercase();
        if NOT_FOUND.iter().any(|m| stderr.contains(m)) {
            return Ok(false);
        }
        bail!("skopeo inspect failed: {}", out.stderr)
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
                 inspect) case \"$*\" in\n\
                   *{DIGEST}) printf '%s\\n' {DIGEST}; exit 0;;\n\
                   *@sha256:b*) echo 'reading manifest: manifest unknown' >&2; exit 1;;\n\
                   *) echo 'pinging container registry: connection refused' >&2; exit 1;;\n\
                 esac;;\n\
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
        let missing = format!("sha256:{}", "b".repeat(64));
        assert!(!reg.has_digest("abc", &missing).await.unwrap());
        // A registry that did not answer has not said the image is missing.
        let unknown = format!("sha256:{}", "c".repeat(64));
        let err = reg.has_digest("abc", &unknown).await.unwrap_err();
        assert!(err.to_string().contains("connection refused"), "{err}");
        // The scratch directory for the digest file is removed after use.
        assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 1);
    }
}
