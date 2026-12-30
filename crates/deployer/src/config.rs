//! Command line and environment configuration. Every flag has a `PERCH_DEPLOYER_*` variable.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use perch_protocol::Target;

use crate::artifacts::{Pipeline, DEFAULT_PIPELINE_REF, DEFAULT_PIPELINE_WORKFLOW};
use crate::converge::DEFAULT_MAX_REMOVALS_PER_PASS;
use crate::manifests::{is_dns_label, is_hostname, ManifestConfig, Resources};
use crate::preview::PreviewSettings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TargetArg {
    Dev,
    Prod,
}

impl From<TargetArg> for Target {
    fn from(value: TargetArg) -> Self {
        match value {
            TargetArg::Dev => Target::Dev,
            TargetArg::Prod => Target::Prod,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ArtifactSourceKind {
    /// Workflow artifacts of the platform repository (work).
    Github,
    /// `<artifact-dir>/<release_id>/` written by a local build script (home lab).
    Dir,
    /// This cluster: a new sandboxed pod builds and checks each release
    /// (`--preview-image`), and its files become one layer on `--runtime-image`.
    Pod,
}

pub const DEFAULT_GITHUB_API_URL: &str = "https://api.github.com";
pub const DEFAULT_WORK_DIR: &str = "/var/tmp/perch-deployer";
pub const DEFAULT_MAX_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DEFAULT_RUNNER_URL: &str = "http://{name}.{namespace}.svc:9000";
/// Request and limit: the project, its built pages and the runner's caches.
const PREVIEW_EPHEMERAL_STORAGE: &str = "1Gi";
/// Artifacts are plain zips; zip64, needed from 4 GiB, is refused.
const MAX_ARTIFACT_BYTES_LIMIT: u64 = u32::MAX as u64;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "perch-deployer",
    about = "Applies fixed manifests for managed apps on one target and reports what runs"
)]
pub struct Args {
    /// Target this deployer serves. It holds that target's rights only.
    #[arg(long, env = "PERCH_DEPLOYER_TARGET", value_enum)]
    pub target: TargetArg,

    /// Management API base URL, such as `https://perch.example.com`.
    #[arg(long, env = "PERCH_DEPLOYER_API_URL")]
    pub api_url: String,

    /// File holding the deployer bearer token. Re-read on every request so rotation works.
    #[arg(long, env = "PERCH_DEPLOYER_TOKEN_FILE")]
    pub token_file: PathBuf,

    /// Namespace whose Deployments, Services, NetworkPolicies and Ingresses this deployer owns.
    #[arg(long, env = "PERCH_DEPLOYER_NAMESPACE")]
    pub namespace: String,

    /// Registry and path prefix that serves this target, such as `registry.example.com/apps`.
    /// Image repositories are `<registry>/<app_id>`.
    #[arg(long, env = "PERCH_DEPLOYER_REGISTRY")]
    pub registry: String,

    /// Containers auth file for `--registry` (push on dev, copy destination on prod).
    #[arg(long, env = "PERCH_DEPLOYER_REGISTRY_AUTHFILE")]
    pub registry_authfile: Option<PathBuf>,

    /// Lab only: talk to `--registry` without TLS verification.
    #[arg(
        long,
        env = "PERCH_DEPLOYER_INSECURE_REGISTRY",
        default_value_t = false
    )]
    pub insecure_registry: bool,

    /// Prod only: the dev registry images are copied from by digest.
    #[arg(long, env = "PERCH_DEPLOYER_SOURCE_REGISTRY")]
    pub source_registry: Option<String>,

    /// Containers auth file for `--source-registry` (read access only).
    #[arg(long, env = "PERCH_DEPLOYER_SOURCE_REGISTRY_AUTHFILE")]
    pub source_registry_authfile: Option<PathBuf>,

    /// Lab only: talk to `--source-registry` without TLS verification.
    #[arg(
        long,
        env = "PERCH_DEPLOYER_INSECURE_SOURCE_REGISTRY",
        default_value_t = false
    )]
    pub insecure_source_registry: bool,

    /// `skopeo` binary used for every registry operation.
    #[arg(long, env = "PERCH_DEPLOYER_SKOPEO_PATH", default_value = "skopeo")]
    pub skopeo_path: PathBuf,

    /// Upper bound for one `skopeo` invocation.
    #[arg(
        long,
        env = "PERCH_DEPLOYER_SKOPEO_TIMEOUT_SECS",
        default_value_t = 1800
    )]
    pub skopeo_timeout_secs: u64,

    /// Dev only: where build artifacts come from. Without it the dev deployer serves only
    /// releases whose digest the API already knows.
    #[arg(long, env = "PERCH_DEPLOYER_ARTIFACT_SOURCE", value_enum)]
    pub artifact_source: Option<ArtifactSourceKind>,

    /// Directory for `--artifact-source dir`.
    #[arg(long, env = "PERCH_DEPLOYER_ARTIFACT_DIR")]
    pub artifact_dir: Option<PathBuf>,

    /// GitHub REST base URL. PORT: GitHub Enterprise Server uses `https://<host>/api/v3`.
    #[arg(long, env = "PERCH_DEPLOYER_GITHUB_API_URL", default_value = DEFAULT_GITHUB_API_URL)]
    pub github_api_url: String,

    /// Token with read access to Actions on the pipeline repository only.
    #[arg(long, env = "PERCH_DEPLOYER_GITHUB_TOKEN_FILE")]
    pub github_token_file: Option<PathBuf>,

    /// `owner/name` of the repository that runs the platform build workflow.
    #[arg(long, env = "PERCH_DEPLOYER_PIPELINE_REPO")]
    pub pipeline_repo: Option<String>,

    /// The only workflow in `--pipeline-repo` whose runs are imported.
    #[arg(long, env = "PERCH_DEPLOYER_PIPELINE_WORKFLOW", default_value = DEFAULT_PIPELINE_WORKFLOW)]
    pub pipeline_workflow: String,

    /// Branch an imported run must have been dispatched on (GitHub's `head_branch`).
    #[arg(long, env = "PERCH_DEPLOYER_PIPELINE_REF", default_value = DEFAULT_PIPELINE_REF)]
    pub pipeline_ref: String,

    /// Largest artifact download accepted, in bytes (zip and unpacked `image.tar`). Below
    /// 4 GiB: zip64 artifacts are refused.
    #[arg(long, env = "PERCH_DEPLOYER_MAX_ARTIFACT_BYTES", default_value_t = DEFAULT_MAX_ARTIFACT_BYTES)]
    pub max_artifact_bytes: u64,

    /// Seconds between passes in loop mode.
    #[arg(long, env = "PERCH_DEPLOYER_INTERVAL_SECS", default_value_t = 15)]
    pub interval_secs: u64,

    /// Most running Deployments (replicas at least 1, ready or not) one pass removes for
    /// explicit `absent` entries and expired dev reviews. The rest wait for later passes. A
    /// prod release replaced by the app's newer serving release does not count.
    #[arg(long, env = "PERCH_DEPLOYER_MAX_REMOVALS_PER_PASS", default_value_t = DEFAULT_MAX_REMOVALS_PER_PASS)]
    pub max_removals_per_pass: usize,

    /// Converge once and exit, non-zero if any step failed. Moves no images.
    #[arg(long, env = "PERCH_DEPLOYER_ONCE", default_value_t = false)]
    pub once: bool,

    /// Scratch space for downloads and `skopeo` temporary files. Never the RAM-backed `/tmp`.
    #[arg(long, env = "PERCH_DEPLOYER_WORK_DIR", default_value = DEFAULT_WORK_DIR)]
    pub work_dir: PathBuf,

    #[arg(long, env = "PERCH_DEPLOYER_CPU_REQUEST", default_value = "100m")]
    pub cpu_request: String,
    #[arg(long, env = "PERCH_DEPLOYER_MEMORY_REQUEST", default_value = "128Mi")]
    pub memory_request: String,
    #[arg(long, env = "PERCH_DEPLOYER_CPU_LIMIT", default_value = "500m")]
    pub cpu_limit: String,
    #[arg(long, env = "PERCH_DEPLOYER_MEMORY_LIMIT", default_value = "384Mi")]
    pub memory_limit: String,
    /// Request and limit for ephemeral storage (includes the 64Mi `/tmp` scratch volume).
    #[arg(
        long,
        env = "PERCH_DEPLOYER_EPHEMERAL_STORAGE",
        default_value = "128Mi"
    )]
    pub ephemeral_storage: String,

    /// Dev only: `template=image`, the development image that previews of that template run in,
    /// pinned by digest. Repeatable; the environment form is comma-separated. Without any,
    /// this deployer runs no previews.
    #[arg(
        long = "preview-image",
        env = "PERCH_DEPLOYER_PREVIEW_IMAGES",
        value_delimiter = ','
    )]
    pub preview_images: Vec<String>,

    /// Dev only, for `--artifact-source pod`: `template=image`, the runtime image releases of
    /// that template are one layer on, pinned by digest. Repeatable; the environment form is
    /// comma-separated.
    #[arg(
        long = "runtime-image",
        env = "PERCH_DEPLOYER_RUNTIME_IMAGES",
        value_delimiter = ','
    )]
    pub runtime_images: Vec<String>,

    /// Where a preview's runner answers. `{name}` stands for its Service, `{namespace}` for
    /// `--namespace`.
    #[arg(long, env = "PERCH_DEPLOYER_PREVIEW_RUNNER_URL", default_value = DEFAULT_RUNNER_URL)]
    pub preview_runner_url: String,

    #[arg(
        long,
        env = "PERCH_DEPLOYER_PREVIEW_CPU_REQUEST",
        default_value = "250m"
    )]
    pub preview_cpu_request: String,
    #[arg(
        long,
        env = "PERCH_DEPLOYER_PREVIEW_MEMORY_REQUEST",
        default_value = "512Mi"
    )]
    pub preview_memory_request: String,
    #[arg(long, env = "PERCH_DEPLOYER_PREVIEW_CPU_LIMIT", default_value = "2")]
    pub preview_cpu_limit: String,
    #[arg(
        long,
        env = "PERCH_DEPLOYER_PREVIEW_MEMORY_LIMIT",
        default_value = "1536Mi"
    )]
    pub preview_memory_limit: String,

    /// Image pull secret for app pods. Repeatable; the environment form is comma-separated.
    #[arg(
        long = "image-pull-secret",
        env = "PERCH_DEPLOYER_IMAGE_PULL_SECRETS",
        value_delimiter = ','
    )]
    pub image_pull_secrets: Vec<String>,

    /// Namespace of the forward-auth proxy, the only peer allowed to reach app pods.
    #[arg(long, env = "PERCH_DEPLOYER_GATEWAY_NAMESPACE")]
    pub gateway_namespace: String,

    /// `key=value` pod label of the gateway inside `--gateway-namespace`. Required: app pods
    /// admit traffic only from pods with this label.
    #[arg(long, env = "PERCH_DEPLOYER_GATEWAY_POD_LABEL")]
    pub gateway_pod_label: String,

    /// Domain app hosts live under, such as `apps.example.com`. A desired entry whose host is
    /// not exactly one label under it is refused.
    #[arg(long, env = "PERCH_DEPLOYER_APPS_DOMAIN")]
    pub apps_domain: String,

    /// `ingressClassName` for app Ingresses. Omitted means the cluster default class.
    #[arg(long, env = "PERCH_DEPLOYER_INGRESS_CLASS")]
    pub ingress_class: Option<String>,

    /// `key=value` annotation for every app Ingress, the `/` route (forward auth, cookie
    /// and header stripping). Never applied to `/_perch/`. Repeatable on the command line;
    /// the environment form carries one annotation.
    #[arg(long = "ingress-annotation", env = "PERCH_DEPLOYER_INGRESS_ANNOTATION")]
    pub ingress_annotations: Vec<String>,

    /// `key=value` annotation for every `/_perch/` Ingress, the sign-in callback route to the
    /// API. Repeatable on the command line; the environment form carries one annotation.
    #[arg(
        long = "auth-ingress-annotation",
        env = "PERCH_DEPLOYER_AUTH_INGRESS_ANNOTATION"
    )]
    pub auth_ingress_annotations: Vec<String>,

    /// Service in this namespace that reaches the API, used for `/_perch/` on app origins.
    #[arg(long, env = "PERCH_DEPLOYER_AUTH_SERVICE_NAME")]
    pub auth_service_name: String,

    #[arg(long, env = "PERCH_DEPLOYER_AUTH_SERVICE_PORT", default_value_t = 80)]
    pub auth_service_port: u16,

    /// TLS secret for app hosts (a wildcard certificate for the apps site).
    #[arg(long, env = "PERCH_DEPLOYER_TLS_SECRET")]
    pub tls_secret: Option<String>,
}

/// Where dev artifacts come from, after validation.
#[derive(Debug, Clone)]
pub enum ArtifactSettings {
    Github {
        api_url: String,
        token_file: PathBuf,
        pipeline: Pipeline,
        max_bytes: u64,
    },
    Dir {
        dir: PathBuf,
        max_bytes: u64,
    },
    Pod {
        runtime_images: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone)]
pub struct RegistrySettings {
    pub skopeo_path: PathBuf,
    pub timeout_secs: u64,
    pub registry: String,
    pub authfile: Option<PathBuf>,
    pub insecure: bool,
    pub source_registry: Option<String>,
    pub source_authfile: Option<PathBuf>,
    pub source_insecure: bool,
    pub work_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub target: Target,
    pub api_url: String,
    pub token_file: PathBuf,
    pub namespace: String,
    pub manifests: ManifestConfig,
    pub registry: RegistrySettings,
    pub artifacts: Option<ArtifactSettings>,
    pub previews: Option<PreviewSettings>,
    pub interval_secs: u64,
    pub max_removals_per_pass: usize,
    pub once: bool,
    pub work_dir: PathBuf,
}

impl Args {
    pub fn into_settings(self) -> Result<Settings> {
        let target: Target = self.target.into();
        let api_url = url::Url::parse(&self.api_url).context("--api-url is not a URL")?;
        if !matches!(api_url.scheme(), "http" | "https") {
            bail!("--api-url must be http or https");
        }
        if !is_dns_label(&self.namespace) {
            bail!("--namespace is not a valid namespace name");
        }
        let registry = normalize_registry(&self.registry).context("--registry")?;
        let source_registry = match (&self.source_registry, target) {
            (Some(raw), _) => Some(normalize_registry(raw).context("--source-registry")?),
            (None, Target::Prod) => bail!("--source-registry is required on the prod target"),
            (None, Target::Dev) => None,
        };
        if self.work_dir.starts_with("/tmp") {
            bail!("--work-dir must not be under /tmp: it is RAM-backed on some hosts and images are large");
        }
        if !self.work_dir.is_absolute() {
            bail!("--work-dir must be an absolute path");
        }
        if self.max_artifact_bytes == 0 || self.max_artifact_bytes >= MAX_ARTIFACT_BYTES_LIMIT {
            bail!(
                "--max-artifact-bytes must be between 1 and {}",
                MAX_ARTIFACT_BYTES_LIMIT - 1
            );
        }

        let artifacts = match (self.artifact_source, target) {
            (Some(_), Target::Prod) => {
                bail!("--artifact-source is for the dev target only; prod copies images by digest")
            }
            (None, _) => None,
            (Some(ArtifactSourceKind::Dir), Target::Dev) => Some(ArtifactSettings::Dir {
                dir: self
                    .artifact_dir
                    .clone()
                    .context("--artifact-dir is required with --artifact-source dir")?,
                max_bytes: self.max_artifact_bytes,
            }),
            (Some(ArtifactSourceKind::Pod), Target::Dev) => {
                let runtime_images = images_by_template(&self.runtime_images, "--runtime-image")?;
                if runtime_images.is_empty() || self.preview_images.is_empty() {
                    bail!("--artifact-source pod needs --preview-image and --runtime-image");
                }
                Some(ArtifactSettings::Pod { runtime_images })
            }
            (Some(ArtifactSourceKind::Github), Target::Dev) => {
                let pipeline_repo = self
                    .pipeline_repo
                    .clone()
                    .context("--pipeline-repo is required with --artifact-source github")?;
                if !is_owner_repo(&pipeline_repo) {
                    bail!("--pipeline-repo must be owner/name");
                }
                if !is_workflow_path(&self.pipeline_workflow) {
                    bail!(
                        "--pipeline-workflow must be a .yml or .yaml file under .github/workflows/"
                    );
                }
                if !is_branch_name(&self.pipeline_ref) {
                    bail!("--pipeline-ref must be a branch name such as main, not refs/heads/...");
                }
                let api = url::Url::parse(&self.github_api_url)
                    .context("--github-api-url is not a URL")?;
                if !matches!(api.scheme(), "http" | "https") {
                    bail!("--github-api-url must be http or https");
                }
                Some(ArtifactSettings::Github {
                    api_url: self.github_api_url.trim_end_matches('/').to_string(),
                    token_file: self
                        .github_token_file
                        .clone()
                        .context("--github-token-file is required with --artifact-source github")?,
                    pipeline: Pipeline {
                        repo: pipeline_repo,
                        workflow: self.pipeline_workflow.clone(),
                        git_ref: self.pipeline_ref.clone(),
                    },
                    max_bytes: self.max_artifact_bytes,
                })
            }
        };

        let gateway_pod_label = parse_key_value(&self.gateway_pod_label)
            .ok()
            .filter(|(k, v)| is_label_key(k) && is_label_value(v))
            .context(
                "--gateway-pod-label must be key=value with a non-empty label key and value",
            )?;
        if !is_hostname(&self.apps_domain) || !self.apps_domain.contains('.') {
            bail!("--apps-domain must be a lowercase domain such as apps.example.com");
        }
        let ingress_annotations =
            parse_annotations(&self.ingress_annotations, "--ingress-annotation")?;
        let auth_ingress_annotations =
            parse_annotations(&self.auth_ingress_annotations, "--auth-ingress-annotation")?;
        for name in &self.image_pull_secrets {
            if !is_dns_subdomain(name) {
                bail!("--image-pull-secret {name:?} is not a valid secret name");
            }
        }
        if !is_dns_label(&self.gateway_namespace) {
            bail!("--gateway-namespace is not a valid namespace name");
        }
        if !is_dns_label(&self.auth_service_name) {
            bail!("--auth-service-name is not a valid service name");
        }
        if let Some(secret) = &self.tls_secret {
            if !is_dns_subdomain(secret) {
                bail!("--tls-secret is not a valid secret name");
            }
        }
        if let Some(class) = &self.ingress_class {
            if !is_dns_subdomain(class) {
                bail!("--ingress-class is not a valid class name");
            }
        }
        for (flag, value) in [
            ("--cpu-request", &self.cpu_request),
            ("--memory-request", &self.memory_request),
            ("--cpu-limit", &self.cpu_limit),
            ("--memory-limit", &self.memory_limit),
            ("--ephemeral-storage", &self.ephemeral_storage),
            ("--preview-cpu-request", &self.preview_cpu_request),
            ("--preview-memory-request", &self.preview_memory_request),
            ("--preview-cpu-limit", &self.preview_cpu_limit),
            ("--preview-memory-limit", &self.preview_memory_limit),
        ] {
            if !is_quantity(value) {
                bail!("{flag} {value:?} is not a Kubernetes quantity");
            }
        }
        if self.interval_secs == 0 {
            bail!("--interval-secs must be at least 1");
        }

        let images = images_by_template(&self.preview_images, "--preview-image")?;
        if target == Target::Prod && !images.is_empty() {
            bail!("--preview-image is for the dev target only");
        }
        let runner_url = self
            .preview_runner_url
            .trim_end_matches('/')
            .replace("{namespace}", &self.namespace);
        if !runner_url.starts_with("http://") && !runner_url.starts_with("https://") {
            bail!("--preview-runner-url must be http or https");
        }
        let previews = (!images.is_empty()).then(|| PreviewSettings {
            images,
            runner_url,
            resources: Resources {
                cpu_request: self.preview_cpu_request,
                memory_request: self.preview_memory_request,
                cpu_limit: self.preview_cpu_limit,
                memory_limit: self.preview_memory_limit,
                ephemeral_storage: PREVIEW_EPHEMERAL_STORAGE.into(),
            },
        });

        Ok(Settings {
            target,
            api_url: self.api_url.trim_end_matches('/').to_string(),
            token_file: self.token_file,
            namespace: self.namespace.clone(),
            manifests: ManifestConfig {
                target,
                namespace: self.namespace,
                registry: registry.clone(),
                resources: Resources {
                    cpu_request: self.cpu_request,
                    memory_request: self.memory_request,
                    cpu_limit: self.cpu_limit,
                    memory_limit: self.memory_limit,
                    ephemeral_storage: self.ephemeral_storage,
                },
                image_pull_secrets: self.image_pull_secrets,
                gateway_namespace: self.gateway_namespace,
                gateway_pod_label,
                apps_domain: self.apps_domain,
                ingress_class: self.ingress_class,
                ingress_annotations,
                auth_ingress_annotations,
                auth_service_name: self.auth_service_name,
                auth_service_port: self.auth_service_port,
                tls_secret: self.tls_secret,
            },
            registry: RegistrySettings {
                skopeo_path: self.skopeo_path,
                timeout_secs: self.skopeo_timeout_secs,
                registry,
                authfile: self.registry_authfile,
                insecure: self.insecure_registry,
                source_registry,
                source_authfile: self.source_registry_authfile,
                source_insecure: self.insecure_source_registry,
                work_dir: self.work_dir.clone(),
            },
            artifacts,
            previews,
            interval_secs: self.interval_secs,
            max_removals_per_pass: self.max_removals_per_pass,
            once: self.once,
            work_dir: self.work_dir,
        })
    }
}

fn images_by_template(raw: &[String], flag: &str) -> Result<BTreeMap<String, String>> {
    let mut images = BTreeMap::new();
    for item in raw {
        let (template, image) = parse_key_value(item).context(flag.to_string())?;
        if !is_dns_label(&template) || image.is_empty() || image.contains(char::is_whitespace) {
            bail!("{flag} {item:?} is not template=image");
        }
        images.insert(template, image);
    }
    Ok(images)
}

fn parse_annotations(raw: &[String], flag: &str) -> Result<BTreeMap<String, String>> {
    let mut annotations = BTreeMap::new();
    for item in raw {
        let (k, v) = parse_key_value(item).context(flag.to_string())?;
        if k.starts_with("perch.io/") {
            bail!("{flag} must not set the deployer's own perch.io/ keys");
        }
        annotations.insert(k, v);
    }
    Ok(annotations)
}

fn parse_key_value(raw: &str) -> Result<(String, String)> {
    let Some((k, v)) = raw.split_once('=') else {
        bail!("expected key=value");
    };
    let k = k.trim();
    if k.is_empty() || k.len() > 253 || k.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid key {k:?}");
    }
    if v.chars().any(char::is_control) {
        bail!("value for {k:?} contains control characters");
    }
    Ok((k.to_string(), v.to_string()))
}

/// `host[:port][/path]` without scheme, tag, digest or trailing slash.
fn normalize_registry(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty()
        || trimmed.contains("://")
        || trimmed.contains('@')
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c.is_ascii_uppercase())
    {
        bail!("expected a lowercase registry host and optional path, such as registry.example.com/apps");
    }
    Ok(trimmed.to_string())
}

fn is_owner_repo(raw: &str) -> bool {
    let mut parts = raw.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    [owner, repo].iter().all(|p| {
        !p.is_empty()
            && p.len() <= 100
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    })
}

/// `[prefix/]name` as Kubernetes label keys allow.
fn is_label_key(raw: &str) -> bool {
    let (prefix, name) = match raw.rsplit_once('/') {
        Some((prefix, name)) => (Some(prefix), name),
        None => (None, raw),
    };
    prefix.is_none_or(is_dns_subdomain) && is_label_value(name)
}

/// Non-empty, at most 63 characters, alphanumeric at both ends with `-`, `_`, `.` inside.
fn is_label_value(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 63
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && raw.starts_with(|c: char| c.is_ascii_alphanumeric())
        && raw.ends_with(|c: char| c.is_ascii_alphanumeric())
}

fn is_workflow_path(raw: &str) -> bool {
    raw.strip_prefix(".github/workflows/").is_some_and(|file| {
        !file.is_empty()
            && !file.contains('/')
            && (file.ends_with(".yml") || file.ends_with(".yaml"))
            && file
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    })
}

fn is_branch_name(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 255
        && !raw.starts_with("refs/")
        && !raw.starts_with('/')
        && !raw.ends_with('/')
        && !raw.contains("..")
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

fn is_dns_subdomain(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 253 && raw.split('.').all(is_dns_label)
}

/// Accepts the plain forms used for CPU, memory and storage (`100m`, `0.5`, `128Mi`, `1G`).
fn is_quantity(raw: &str) -> bool {
    let digits_end = raw
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(raw.len());
    let (number, suffix) = raw.split_at(digits_end);
    !number.is_empty()
        && number.chars().filter(|c| *c == '.').count() <= 1
        && !number.starts_with('.')
        && !number.ends_with('.')
        && matches!(
            suffix,
            "" | "m" | "k" | "M" | "G" | "T" | "Ki" | "Mi" | "Gi" | "Ti"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args() -> Vec<&'static str> {
        vec![
            "perch-deployer",
            "--target",
            "dev",
            "--api-url",
            "https://perch.example.com",
            "--token-file",
            "/var/run/secrets/deployer/token",
            "--namespace",
            "perch-apps-dev",
            "--registry",
            "registry.example.com/apps",
            "--gateway-namespace",
            "traefik",
            "--auth-service-name",
            "perch-api",
            "--gateway-pod-label",
            "app.kubernetes.io/name=traefik",
            "--apps-domain",
            "apps.example.com",
        ]
    }

    /// `base_args` with `flag`'s value replaced, or the flag and its value removed.
    fn with(flag: &str, value: Option<&'static str>) -> Vec<&'static str> {
        let mut argv = base_args();
        let at = argv.iter().position(|a| *a == flag).unwrap();
        match value {
            Some(v) => argv[at + 1] = v,
            None => {
                argv.drain(at..at + 2);
            }
        }
        argv
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let s = Args::try_parse_from(base_args())
            .unwrap()
            .into_settings()
            .unwrap();
        assert_eq!(s.target, Target::Dev);
        assert_eq!(s.interval_secs, 15);
        assert_eq!(s.work_dir, PathBuf::from(DEFAULT_WORK_DIR));
        assert_eq!(s.manifests.resources.cpu_request, "100m");
        assert_eq!(s.manifests.resources.memory_request, "128Mi");
        assert_eq!(s.manifests.resources.cpu_limit, "500m");
        assert_eq!(s.manifests.resources.memory_limit, "384Mi");
        assert_eq!(s.manifests.resources.ephemeral_storage, "128Mi");
        assert_eq!(s.manifests.namespace, "perch-apps-dev");
        assert_eq!(s.manifests.auth_service_port, 80);
        assert!(s.artifacts.is_none());
        assert!(!s.registry.insecure);
        assert_eq!(s.max_removals_per_pass, 5);
        assert!(s.manifests.ingress_annotations.is_empty());
        assert!(s.manifests.auth_ingress_annotations.is_empty());
        assert_eq!(s.manifests.apps_domain, "apps.example.com");

        let mut argv = base_args();
        argv.extend([
            "--artifact-source",
            "github",
            "--pipeline-repo",
            "contoso/platform",
            "--github-token-file",
            "/var/run/secrets/github/token",
        ]);
        let s = Args::try_parse_from(argv).unwrap().into_settings().unwrap();
        match s.artifacts {
            Some(ArtifactSettings::Github { pipeline, .. }) => {
                assert_eq!(pipeline.workflow, ".github/workflows/app-release.yml");
                assert_eq!(pipeline.git_ref, "main");
                assert_eq!(pipeline.repo, "contoso/platform");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_gateway_label_and_apps_domain_are_required_and_well_formed() {
        for flag in ["--gateway-pod-label", "--apps-domain"] {
            assert!(
                Args::try_parse_from(with(flag, None)).is_err(),
                "{flag} is required"
            );
        }
        for label in [
            "", "=", "=traefik", "app=", "app", " =x", "app= ", "a b=c", "app=-x",
        ] {
            let parsed = Args::try_parse_from(with("--gateway-pod-label", Some(label))).unwrap();
            assert!(parsed.into_settings().is_err(), "{label:?} should fail");
        }
        for domain in [
            "",
            "com",
            "Apps.example.com",
            "apps..example.com",
            "*.example.com",
        ] {
            let parsed = Args::try_parse_from(with("--apps-domain", Some(domain))).unwrap();
            assert!(parsed.into_settings().is_err(), "{domain:?} should fail");
        }
        let s = Args::try_parse_from(with("--gateway-pod-label", Some("app=traefik")))
            .unwrap()
            .into_settings()
            .unwrap();
        assert_eq!(
            s.manifests.gateway_pod_label,
            ("app".into(), "traefik".into())
        );
    }

    #[test]
    fn pipeline_workflow_and_ref_are_validated() {
        let github = [
            "--artifact-source",
            "github",
            "--pipeline-repo",
            "contoso/platform",
            "--github-token-file",
            "/var/run/secrets/github/token",
        ];
        for (flag, value) in [
            ("--pipeline-workflow", "app-release.yml"),
            ("--pipeline-workflow", ".github/workflows/../x.yml"),
            ("--pipeline-workflow", ".github/workflows/release.sh"),
            ("--pipeline-ref", "refs/heads/main"),
            ("--pipeline-ref", ""),
            ("--pipeline-ref", "a b"),
        ] {
            let mut argv = base_args();
            argv.extend(github);
            argv.extend([flag, value]);
            let parsed = Args::try_parse_from(argv).unwrap();
            assert!(
                parsed.into_settings().is_err(),
                "{flag} {value:?} should fail"
            );
        }
        let mut argv = base_args();
        argv.extend(github);
        argv.extend([
            "--pipeline-workflow",
            ".github/workflows/build.yaml",
            "--pipeline-ref",
            "release/2027",
        ]);
        assert!(Args::try_parse_from(argv).unwrap().into_settings().is_ok());
    }

    #[test]
    fn rejects_unsafe_or_incomplete_settings() {
        let cases: Vec<Vec<&str>> = vec![
            vec!["--work-dir", "/tmp/deployer"],
            vec!["--artifact-source", "github"],
            vec!["--artifact-source", "dir"],
            vec!["--ingress-annotation", "perch.io/revision=9"],
            vec!["--auth-ingress-annotation", "perch.io/release-number=1"],
            vec!["--auth-ingress-annotation", "novalue"],
            vec!["--ingress-annotation", "novalue"],
            vec!["--memory-limit", "lots"],
            vec!["--max-artifact-bytes", "4294967295"],
            vec!["--max-artifact-bytes", "0"],
        ];
        for extra in cases {
            let mut argv = base_args();
            argv.extend(extra.iter().copied());
            let parsed = Args::try_parse_from(argv).unwrap();
            assert!(parsed.into_settings().is_err(), "{extra:?} should fail");
        }
        for registry in [
            "https://registry.example.com",
            "Registry.example.com",
            "r.example.com@sha256:x",
        ] {
            let mut argv = base_args();
            let at = argv.iter().position(|a| *a == "--registry").unwrap();
            argv[at + 1] = registry;
            let parsed = Args::try_parse_from(argv).unwrap();
            assert!(parsed.into_settings().is_err(), "{registry} should fail");
        }
        let mut prod = base_args();
        prod[2] = "prod";
        assert!(Args::try_parse_from(prod.clone())
            .unwrap()
            .into_settings()
            .is_err());
        prod.extend(["--source-registry", "registry.example.com/apps-dev"]);
        assert!(Args::try_parse_from(prod).unwrap().into_settings().is_ok());
    }

    #[test]
    fn annotations_split_on_the_first_equals_sign() {
        let mut argv = base_args();
        argv.extend([
            "--ingress-annotation",
            "example.com/auth-url=https://perch.example.com/gateway/v1/authz?a=b",
            "--ingress-annotation",
            "traefik.ingress.kubernetes.io/router.middlewares=perch-forward-auth@kubernetescrd",
            "--auth-ingress-annotation",
            "traefik.ingress.kubernetes.io/router.middlewares=perch-callback@kubernetescrd",
            "--max-removals-per-pass",
            "0",
        ]);
        let s = Args::try_parse_from(argv).unwrap().into_settings().unwrap();
        assert_eq!(
            s.manifests.ingress_annotations["example.com/auth-url"],
            "https://perch.example.com/gateway/v1/authz?a=b"
        );
        // The two annotation flags never mix.
        assert_eq!(s.manifests.ingress_annotations.len(), 2);
        assert_eq!(s.manifests.auth_ingress_annotations.len(), 1);
        assert_eq!(
            s.manifests.auth_ingress_annotations
                ["traefik.ingress.kubernetes.io/router.middlewares"],
            "perch-callback@kubernetescrd"
        );
        assert_eq!(s.max_removals_per_pass, 0);
        assert_eq!(
            s.manifests.gateway_pod_label,
            ("app.kubernetes.io/name".into(), "traefik".into())
        );
    }

    #[test]
    fn quantities() {
        for ok in ["100m", "0.5", "128Mi", "1G", "2"] {
            assert!(is_quantity(ok), "{ok}");
        }
        for bad in ["", "m", "1.2.3", "12XB", ".5", "-1"] {
            assert!(!is_quantity(bad), "{bad}");
        }
    }
}
