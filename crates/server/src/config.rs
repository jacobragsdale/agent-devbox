use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use perch_protocol::DirectoryKind;
use perch_source::{GitHubConfig, SourceConfig};

use crate::apps::web::normalize_host;
use crate::apps::Builds;

/// Where managed application source is stored and built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SourceKind {
    /// Lost on restart. Tests and `--dev-auth` demos only.
    Memory,
    /// Bare repositories under `--source-local-dir`. The home lab.
    Local,
    Github,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AudienceDirectory {
    Ad,
    Entra,
}

impl From<AudienceDirectory> for DirectoryKind {
    fn from(value: AudienceDirectory) -> Self {
        match value {
            AudienceDirectory::Ad => DirectoryKind::Ad,
            AudienceDirectory::Entra => DirectoryKind::Entra,
        }
    }
}

/// Settings for managed applications. PORT: every GitHub value, the portal URL
/// and the two directory groups are filled in the work copy.
#[derive(Clone, Debug, clap::Args)]
pub struct AppArgs {
    /// Directory of app templates (`<dir>/<name>/template.toml` and `project/`).
    #[arg(long, env = "PERCH_TEMPLATES_DIR", default_value = "templates")]
    pub templates_dir: PathBuf,
    /// Source host for app repositories and builds. Defaults to `memory`.
    #[arg(long = "source", env = "PERCH_SOURCE", value_enum)]
    pub source: Option<SourceKind>,
    #[arg(long, env = "PERCH_SOURCE_LOCAL_DIR")]
    pub source_local_dir: Option<PathBuf>,
    /// Program started for each dispatched lab build.
    #[arg(long, env = "PERCH_SOURCE_LOCAL_BUILD_COMMAND")]
    pub source_local_build_command: Option<PathBuf>,
    /// PORT: `https://api.github.com` or the GHE.com data-residency API host.
    #[arg(
        long,
        env = "PERCH_GITHUB_API_URL",
        default_value = "https://api.github.com"
    )]
    pub github_api_url: String,
    /// PORT: the organization that holds app repositories and nothing else.
    #[arg(long, env = "PERCH_GITHUB_ORG")]
    pub github_org: Option<String>,
    #[arg(long, env = "PERCH_GITHUB_PROVISIONING_APP_ID")]
    pub github_provisioning_app_id: Option<String>,
    #[arg(long, env = "PERCH_GITHUB_PROVISIONING_KEY_PATH")]
    pub github_provisioning_key_path: Option<PathBuf>,
    #[arg(long, env = "PERCH_GITHUB_CONTENT_APP_ID")]
    pub github_content_app_id: Option<String>,
    #[arg(long, env = "PERCH_GITHUB_CONTENT_KEY_PATH")]
    pub github_content_key_path: Option<PathBuf>,
    /// Who builds releases: the source host's pipeline, or the dev deployer in a sandboxed
    /// pod (`--artifact-source pod` there).
    #[arg(long, env = "PERCH_BUILDS", value_enum, default_value_t = Builds::Pipeline)]
    pub builds: Builds,
    /// PORT: `owner/name` of the platform repository holding the one build workflow.
    #[arg(long, env = "PERCH_PIPELINE_REPO")]
    pub pipeline_repo: Option<String>,
    #[arg(
        long,
        env = "PERCH_PIPELINE_WORKFLOW",
        default_value = "app-release.yml"
    )]
    pub pipeline_workflow: String,
    #[arg(long, env = "PERCH_PIPELINE_REF", default_value = "main")]
    pub pipeline_ref: String,
    /// Public base URL of the management site (API and portal) for confirmation links.
    /// PORT: the work management origin, such as `https://perch.contoso.internal`.
    #[arg(
        long,
        env = "PERCH_PORTAL_URL",
        default_value = "http://127.0.0.1:8080"
    )]
    pub portal_url: String,
    /// Directory group ID (objectGUID or Entra object ID) of app administrators.
    #[arg(long, env = "PERCH_ADMIN_GROUP")]
    pub admin_group: Option<String>,
    /// Directory group ID of approvers of new production audiences.
    #[arg(long, env = "PERCH_APPROVER_GROUP")]
    pub approver_group: Option<String>,
    /// Directory in which app audiences, approvers and administrators are resolved.
    #[arg(long, env = "PERCH_AUDIENCE_DIRECTORY", value_enum, default_value_t = AudienceDirectory::Ad)]
    pub audience_directory: AudienceDirectory,
    /// Production app origins are `<slug>.<domain>`. PORT: a registrable domain different
    /// from the portal's, such as `apps.contoso-apps.example.com`.
    #[arg(long, env = "PERCH_APPS_PROD_DOMAIN")]
    pub apps_prod_domain: Option<String>,
    /// Review origins are `<slug>-r<number>-<random>.<domain>`. PORT: as above.
    #[arg(long, env = "PERCH_APPS_DEV_DOMAIN")]
    pub apps_dev_domain: Option<String>,
    /// File holding the dev deployer's bearer token; read again when it changes.
    #[arg(long, env = "PERCH_DEPLOYER_TOKEN_DEV_FILE")]
    pub deployer_token_dev_file: Option<PathBuf>,
    /// File holding the prod deployer's bearer token; read again when it changes.
    #[arg(long, env = "PERCH_DEPLOYER_TOKEN_PROD_FILE")]
    pub deployer_token_prod_file: Option<PathBuf>,
    /// File holding the secret the gateway proxy sends to `/gateway/v1/authz`.
    #[arg(long, env = "PERCH_GATEWAY_SECRET_FILE")]
    pub gateway_secret_file: Option<PathBuf>,
}

impl AppArgs {
    /// Lowercases and checks the two app domains. App origins must never share a host
    /// suffix with the management portal, or app pages could read portal cookies.
    /// PORT: the real requirement is a different registrable domain, which this check
    /// cannot see; the work copy must pick domains accordingly.
    fn check_app_domains(&mut self) -> anyhow::Result<()> {
        let portal_host = url::Url::parse(&self.portal_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .ok_or_else(|| anyhow::anyhow!("--portal-url must be an absolute URL"))?;
        let overlaps = |a: &str, b: &str| {
            a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}"))
        };
        for (flag, domain) in [
            ("--apps-prod-domain", &mut self.apps_prod_domain),
            ("--apps-dev-domain", &mut self.apps_dev_domain),
        ] {
            let Some(domain) = domain else { continue };
            *domain = normalize_host(domain)
                .filter(|d| d.contains('.') && d.len() <= 200 && !domain.contains(':'))
                .ok_or_else(|| anyhow::anyhow!("{flag} `{domain}` is not a DNS domain"))?;
            if overlaps(domain, &portal_host) {
                anyhow::bail!(
                    "{flag} `{domain}` overlaps the portal host `{portal_host}`; app origins must be outside the portal's domain"
                );
            }
        }
        if let (Some(p), Some(d)) = (&self.apps_prod_domain, &self.apps_dev_domain) {
            // `<slug>.<prod>` and `<slug>-r1-xxxxxx.<dev>` must never name the same host.
            if overlaps(p, d) {
                anyhow::bail!("--apps-prod-domain and --apps-dev-domain must not overlap");
            }
        }
        Ok(())
    }

    fn source_config(&self) -> anyhow::Result<SourceConfig> {
        Ok(match self.source.unwrap_or(SourceKind::Memory) {
            SourceKind::Memory => SourceConfig::Memory,
            SourceKind::Local => SourceConfig::Local {
                dir: self
                    .source_local_dir
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("--source local requires --source-local-dir"))?,
                build_command: self.source_local_build_command.clone(),
            },
            SourceKind::Github => {
                let missing: Vec<&str> = [
                    ("--github-org", self.github_org.is_none()),
                    (
                        "--github-provisioning-app-id",
                        self.github_provisioning_app_id.is_none(),
                    ),
                    (
                        "--github-provisioning-key-path",
                        self.github_provisioning_key_path.is_none(),
                    ),
                    (
                        "--github-content-app-id",
                        self.github_content_app_id.is_none(),
                    ),
                    (
                        "--github-content-key-path",
                        self.github_content_key_path.is_none(),
                    ),
                    ("--pipeline-repo", self.pipeline_repo.is_none()),
                ]
                .into_iter()
                .filter_map(|(flag, absent)| absent.then_some(flag))
                .collect();
                if !missing.is_empty() {
                    anyhow::bail!("--source github requires {}", missing.join(", "));
                }
                SourceConfig::GitHub(GitHubConfig {
                    api_url: self.github_api_url.trim_end_matches('/').to_string(),
                    org: self.github_org.clone().unwrap_or_default(),
                    provisioning_app_id: self
                        .github_provisioning_app_id
                        .clone()
                        .unwrap_or_default(),
                    provisioning_key_path: self
                        .github_provisioning_key_path
                        .clone()
                        .unwrap_or_default(),
                    content_app_id: self.github_content_app_id.clone().unwrap_or_default(),
                    content_key_path: self.github_content_key_path.clone().unwrap_or_default(),
                    pipeline_repo: self.pipeline_repo.clone().unwrap_or_default(),
                    pipeline_workflow: self.pipeline_workflow.clone(),
                    pipeline_ref: self.pipeline_ref.clone(),
                })
            }
        })
    }
}

/// PORT: directory endpoints and credentials.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct DirectoryConfig {
    #[arg(long, env = "PERCH_LDAP_URL", hide_env_values = true)]
    pub ldap_url: Option<String>,
    #[arg(long, env = "PERCH_LDAP_DOMAIN", hide_env_values = true)]
    pub ldap_domain: Option<String>,
    #[arg(long, env = "PERCH_LDAP_BASE_DN", hide_env_values = true)]
    pub ldap_base_dn: Option<String>,
    #[arg(long, env = "PERCH_LDAP_BIND_DN", hide_env_values = true)]
    pub ldap_bind_dn: Option<String>,
    #[arg(long, env = "PERCH_LDAP_BIND_PASSWORD", hide_env_values = true)]
    pub ldap_bind_password: Option<String>,
    #[arg(long, env = "PERCH_ENTRA_TENANT_ID", hide_env_values = true)]
    pub entra_tenant_id: Option<String>,
    #[arg(long, env = "PERCH_ENTRA_CLIENT_ID", hide_env_values = true)]
    pub entra_client_id: Option<String>,
    #[arg(long, env = "PERCH_ENTRA_CLIENT_SECRET", hide_env_values = true)]
    pub entra_client_secret: Option<String>,
    #[arg(long, env = "PERCH_ENTRA_TOKEN_FILE", hide_env_values = true)]
    pub entra_token_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "perch-server",
    about = "Control plane for perch: the API, the portal and the app gateway check"
)]
pub struct CliArgs {
    #[command(flatten)]
    pub directory: DirectoryConfig,
    #[command(flatten)]
    pub apps: AppArgs,

    #[arg(long, env = "PERCH_LISTEN", default_value = "127.0.0.1:8080")]
    pub listen: SocketAddr,

    /// Path to the static `envs.toml` catalog file.
    #[arg(long, env = "PERCH_CATALOG")]
    pub catalog: PathBuf,

    #[arg(long, env = "PERCH_DATABASE_URL", hide_env_values = true)]
    pub database_url: String,

    /// Signs viewer sessions, sign-in codes and CSRF tokens. Required in non-dev mode.
    #[arg(long, env = "PERCH_JWT_SECRET", hide_env_values = true)]
    pub jwt_secret: Option<String>,

    /// Explicit opt-in flag enabling `X-Dev-User` / `X-Dev-Groups` and `StaticDevDirectory`.
    /// Must stay `false` in production.
    #[arg(long, env = "PERCH_DEV_AUTH", default_value_t = false)]
    pub dev_auth: bool,

    /// Seconds between passes over builds, review expiry and confirmations.
    #[arg(long, env = "PERCH_RECONCILE_INTERVAL_SECS", default_value_t = 30)]
    pub reconcile_interval_secs: u64,
}

/// Checked settings: the arguments, normalised, and what was resolved from them.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub args: CliArgs,
    pub source: SourceConfig,
    pub jwt_secret: String,
}

impl ServerConfig {
    pub fn from_args(mut args: CliArgs) -> anyhow::Result<Self> {
        let jwt_secret = match &args.jwt_secret {
            Some(s) if !s.trim().is_empty() => s.clone(),
            _ if args.dev_auth => {
                tracing::warn!("PERCH_JWT_SECRET not set; using an ephemeral secret (--dev-auth)");
                uuid::Uuid::new_v4().simple().to_string()
            }
            _ => anyhow::bail!("PERCH_JWT_SECRET is required when --dev-auth is not enabled"),
        };
        let source = args.apps.source_config()?;
        let portal_url = &mut args.apps.portal_url;
        portal_url.truncate(portal_url.trim_end_matches('/').len());
        args.apps.check_app_domains()?;
        if args.dev_auth {
            // The dev directory's seeded administrators.
            args.apps
                .admin_group
                .get_or_insert_with(|| crate::auth::DEV_GROUP_ADMIN_ID.to_string());
        }
        args.reconcile_interval_secs = args.reconcile_interval_secs.max(1);
        Ok(Self {
            source,
            jwt_secret,
            args,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(extra: &[&str]) -> anyhow::Result<ServerConfig> {
        let base = [
            "server",
            "--catalog",
            "envs.toml",
            "--database-url",
            "postgres://db",
        ];
        ServerConfig::from_args(CliArgs::parse_from(base.iter().chain(extra)))
    }

    #[test]
    fn the_signing_key_is_required_outside_dev_auth() {
        let err = config(&[]).unwrap_err().to_string();
        assert!(err.contains("PERCH_JWT_SECRET"), "{err}");
        assert!(config(&["--jwt-secret", " "]).is_err());
        assert_eq!(config(&["--jwt-secret", "j"]).unwrap().jwt_secret, "j");
        let dev = config(&["--dev-auth"]).unwrap();
        assert!(!dev.jwt_secret.is_empty());
        assert_eq!(dev.source, SourceConfig::Memory);
    }

    #[test]
    fn github_needs_every_value_and_local_needs_a_directory() {
        let err = config(&["--dev-auth", "--source", "github"])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--github-org") && err.contains("--pipeline-repo"),
            "{err}"
        );
        let cfg = config(&[
            "--dev-auth",
            "--source",
            "github",
            "--github-org",
            "contoso-apps",
            "--github-provisioning-app-id",
            "1",
            "--github-provisioning-key-path",
            "/run/secrets/provisioning.pem",
            "--github-content-app-id",
            "2",
            "--github-content-key-path",
            "/run/secrets/content.pem",
            "--pipeline-repo",
            "contoso/app-pipeline",
            "--portal-url",
            "https://perch.contoso.internal/",
            "--audience-directory",
            "entra",
            "--approver-group",
            "approvers",
        ])
        .unwrap();
        match &cfg.source {
            SourceConfig::GitHub(gh) => {
                assert_eq!(gh.pipeline_workflow, "app-release.yml");
                assert_eq!(gh.pipeline_ref, "main");
                assert_eq!(gh.org, "contoso-apps");
            }
            other => panic!("unexpected {other:?}"),
        }
        let apps = &cfg.args.apps;
        assert_eq!(apps.portal_url, "https://perch.contoso.internal");
        // The dev directory's seeded administrators administer a `--dev-auth` server.
        assert_eq!(
            apps.admin_group.as_deref(),
            Some(crate::auth::DEV_GROUP_ADMIN_ID)
        );
        assert!(config(&["--dev-auth", "--source", "local"]).is_err());
    }

    #[test]
    fn app_domains_stay_off_the_portal() {
        let portal = ["--dev-auth", "--portal-url", "https://perch.example.com"];
        let with = |extra: &[&str]| config(&[&portal[..], extra].concat());
        let cfg = with(&[
            "--apps-prod-domain",
            "Apps.Example.NET.",
            "--apps-dev-domain",
            "review.example.org",
        ])
        .unwrap();
        let apps = &cfg.args.apps;
        assert_eq!(apps.apps_prod_domain.as_deref(), Some("apps.example.net"));
        assert_eq!(apps.apps_dev_domain.as_deref(), Some("review.example.org"));
        for (flag, domain) in [
            ("--apps-prod-domain", "perch.example.com"),
            ("--apps-prod-domain", "example.com"),
            ("--apps-dev-domain", "apps.perch.example.com"),
            ("--apps-dev-domain", "not a domain"),
            ("--apps-dev-domain", "localhost"),
        ] {
            assert!(with(&[flag, domain]).is_err(), "{flag} {domain}");
        }
        assert!(with(&[
            "--apps-prod-domain",
            "apps.example.net",
            "--apps-dev-domain",
            "apps.example.net",
        ])
        .is_err());
    }
}
