use std::net::SocketAddr;
use std::path::PathBuf;

use agent_devbox_protocol::DirectoryKind;
use agent_devbox_source::{GitHubConfig, SourceConfig};
use clap::{Parser, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Role {
    Api,
    Tunnel,
    /// Development convenience only; production Helm deploys `api` and `tunnel` separately.
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RuntimeKind {
    Kube,
    Memory,
}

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

/// How the gateway authorization route answers a request that is not signed in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum GatewayUnauthenticated {
    /// 302 to the sign-in hop for GET/HEAD (Traefik forwardAuth).
    #[default]
    Redirect,
    /// Always 401; the proxy redirects (ingress-nginx `auth-signin`).
    Unauthorized,
}

impl From<GatewayUnauthenticated> for crate::apps::gateway::UnauthenticatedMode {
    fn from(value: GatewayUnauthenticated) -> Self {
        match value {
            GatewayUnauthenticated::Redirect => Self::Redirect,
            GatewayUnauthenticated::Unauthorized => Self::Unauthorized,
        }
    }
}

/// API-only settings for managed applications. PORT: every GitHub value, the portal URL
/// and the two directory groups are filled in the work copy.
#[derive(Clone, Debug, clap::Args)]
pub struct AppArgs {
    /// Directory of app templates (`<dir>/<name>/template.toml` and `project/`).
    #[arg(long, env = "ADB_TEMPLATES_DIR", default_value = "templates")]
    pub templates_dir: PathBuf,
    /// Source host for app repositories and builds. Defaults to `memory`.
    #[arg(long = "source", env = "ADB_SOURCE", value_enum)]
    pub source: Option<SourceKind>,
    #[arg(long, env = "ADB_SOURCE_LOCAL_DIR")]
    pub source_local_dir: Option<PathBuf>,
    /// Program started for each dispatched lab build.
    #[arg(long, env = "ADB_SOURCE_LOCAL_BUILD_COMMAND")]
    pub source_local_build_command: Option<PathBuf>,
    /// PORT: `https://api.github.com` or the GHE.com data-residency API host.
    #[arg(
        long,
        env = "ADB_GITHUB_API_URL",
        default_value = "https://api.github.com"
    )]
    pub github_api_url: String,
    /// PORT: the organization that holds app repositories and nothing else.
    #[arg(long, env = "ADB_GITHUB_ORG")]
    pub github_org: Option<String>,
    #[arg(long, env = "ADB_GITHUB_PROVISIONING_APP_ID")]
    pub github_provisioning_app_id: Option<String>,
    #[arg(long, env = "ADB_GITHUB_PROVISIONING_KEY_PATH")]
    pub github_provisioning_key_path: Option<PathBuf>,
    #[arg(long, env = "ADB_GITHUB_CONTENT_APP_ID")]
    pub github_content_app_id: Option<String>,
    #[arg(long, env = "ADB_GITHUB_CONTENT_KEY_PATH")]
    pub github_content_key_path: Option<PathBuf>,
    /// PORT: `owner/name` of the platform repository holding the one build workflow.
    #[arg(long, env = "ADB_PIPELINE_REPO")]
    pub pipeline_repo: Option<String>,
    #[arg(long, env = "ADB_PIPELINE_WORKFLOW", default_value = "app-release.yml")]
    pub pipeline_workflow: String,
    #[arg(long, env = "ADB_PIPELINE_REF", default_value = "main")]
    pub pipeline_ref: String,
    /// Public base URL of the management site (API and portal) for confirmation links.
    /// PORT: the work management origin, such as `https://devbox.contoso.internal`.
    #[arg(long, env = "ADB_PORTAL_URL", default_value = "http://127.0.0.1:8080")]
    pub portal_url: String,
    /// Directory group ID (objectGUID or Entra object ID) of app administrators.
    #[arg(long, env = "ADB_ADMIN_GROUP")]
    pub admin_group: Option<String>,
    /// Directory group ID of approvers of new production audiences.
    #[arg(long, env = "ADB_APPROVER_GROUP")]
    pub approver_group: Option<String>,
    /// Directory in which app audiences, approvers and administrators are resolved.
    #[arg(long, env = "ADB_AUDIENCE_DIRECTORY", value_enum, default_value_t = AudienceDirectory::Ad)]
    pub audience_directory: AudienceDirectory,
    /// Production app origins are `<slug>.<domain>`. PORT: a registrable domain different
    /// from the portal's, such as `apps.contoso-apps.example.com`.
    #[arg(long, env = "ADB_APPS_PROD_DOMAIN")]
    pub apps_prod_domain: Option<String>,
    /// Review origins are `<slug>-r<number>-<random>.<domain>`. PORT: as above.
    #[arg(long, env = "ADB_APPS_DEV_DOMAIN")]
    pub apps_dev_domain: Option<String>,
    /// File holding the dev deployer's bearer token; read again when it changes.
    #[arg(long, env = "ADB_DEPLOYER_TOKEN_DEV_FILE")]
    pub deployer_token_dev_file: Option<PathBuf>,
    /// File holding the prod deployer's bearer token; read again when it changes.
    #[arg(long, env = "ADB_DEPLOYER_TOKEN_PROD_FILE")]
    pub deployer_token_prod_file: Option<PathBuf>,
    /// File holding the secret the gateway proxy sends to `/gateway/v1/authz`.
    #[arg(long, env = "ADB_GATEWAY_SECRET_FILE")]
    pub gateway_secret_file: Option<PathBuf>,
    /// `redirect` for proxies that pass a 302 to the browser; `unauthorized` for
    /// ingress-nginx, whose `auth-signin` annotation does the redirect.
    #[arg(long, env = "ADB_GATEWAY_UNAUTHENTICATED", value_enum, default_value_t = GatewayUnauthenticated::Redirect)]
    pub gateway_unauthenticated: GatewayUnauthenticated,
}

impl AppArgs {
    /// True when a setting that only the API may hold is present.
    fn has_api_only_settings(&self) -> bool {
        self.source.is_some()
            || self.source_local_dir.is_some()
            || self.source_local_build_command.is_some()
            || self.github_provisioning_key_path.is_some()
            || self.github_content_key_path.is_some()
            || self.github_provisioning_app_id.is_some()
            || self.github_content_app_id.is_some()
            || self.apps_prod_domain.is_some()
            || self.apps_dev_domain.is_some()
            || self.deployer_token_dev_file.is_some()
            || self.deployer_token_prod_file.is_some()
            || self.gateway_secret_file.is_some()
    }

    /// The two app domains, lowercased and checked. App origins must never share a host
    /// suffix with the management portal, or app pages could read portal cookies.
    /// PORT: the real requirement is a different registrable domain, which this check
    /// cannot see; the work copy must pick domains accordingly.
    fn app_domains(&self, portal_url: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
        let portal_host = url::Url::parse(portal_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .ok_or_else(|| anyhow::anyhow!("--portal-url must be an absolute URL"))?;
        let overlaps = |a: &str, b: &str| {
            a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}"))
        };
        let mut out = Vec::new();
        for (flag, raw) in [
            ("--apps-prod-domain", &self.apps_prod_domain),
            ("--apps-dev-domain", &self.apps_dev_domain),
        ] {
            let Some(raw) = raw else {
                out.push(None);
                continue;
            };
            let domain = raw.trim().trim_end_matches('.').to_ascii_lowercase();
            let valid = domain.contains('.')
                && domain.len() <= 200
                && domain.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                });
            if !valid {
                anyhow::bail!("{flag} `{raw}` is not a DNS domain");
            }
            if overlaps(&domain, &portal_host) {
                anyhow::bail!(
                    "{flag} `{domain}` overlaps the portal host `{portal_host}`; app origins must be outside the portal's domain"
                );
            }
            out.push(Some(domain));
        }
        let (prod, dev) = (out[0].clone(), out[1].clone());
        if let (Some(p), Some(d)) = (&prod, &dev) {
            // `<slug>.<prod>` and `<slug>-r1-xxxxxx.<dev>` must never name the same host.
            if overlaps(p, d) {
                anyhow::bail!("--apps-prod-domain and --apps-dev-domain must not overlap");
            }
        }
        Ok((prod, dev))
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

/// PORT: API-only directory endpoints and credentials.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct DirectoryConfig {
    #[arg(long, env = "ADB_LDAP_URL", hide_env_values = true)]
    pub ldap_url: Option<String>,
    #[arg(long, env = "ADB_LDAP_DOMAIN", hide_env_values = true)]
    pub ldap_domain: Option<String>,
    #[arg(long, env = "ADB_LDAP_BASE_DN", hide_env_values = true)]
    pub ldap_base_dn: Option<String>,
    #[arg(long, env = "ADB_LDAP_BIND_DN", hide_env_values = true)]
    pub ldap_bind_dn: Option<String>,
    #[arg(long, env = "ADB_LDAP_BIND_PASSWORD", hide_env_values = true)]
    pub ldap_bind_password: Option<String>,
    #[arg(long, env = "ADB_ENTRA_TENANT_ID", hide_env_values = true)]
    pub entra_tenant_id: Option<String>,
    #[arg(long, env = "ADB_ENTRA_CLIENT_ID", hide_env_values = true)]
    pub entra_client_id: Option<String>,
    #[arg(long, env = "ADB_ENTRA_CLIENT_SECRET", hide_env_values = true)]
    pub entra_client_secret: Option<String>,
    #[arg(long, env = "ADB_ENTRA_TOKEN_FILE", hide_env_values = true)]
    pub entra_token_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "agent-devbox-server",
    about = "Control plane and WebSocket SSH tunnel relay for agent-devbox"
)]
pub struct CliArgs {
    #[command(flatten)]
    pub directory: DirectoryConfig,
    #[command(flatten)]
    pub apps: AppArgs,
    /// Process role (`api`, `tunnel`, or dev-only `all`).
    #[arg(long, env = "ADB_ROLE", value_enum, default_value_t = Role::All)]
    pub role: Role,

    /// TCP listen address. Defaults to 127.0.0.1:8080 for `api`/`all` and 127.0.0.1:8081 for `tunnel`.
    #[arg(long, env = "ADB_LISTEN")]
    pub listen: Option<SocketAddr>,

    /// Path to static `envs.toml` catalog file (required for `api` and `all`).
    #[arg(long, env = "ADB_CATALOG")]
    pub catalog: Option<PathBuf>,

    /// Optional PostgreSQL URL. When omitted (dev/test), uses in-memory store.
    #[arg(long, env = "ADB_DATABASE_URL")]
    pub database_url: Option<String>,

    /// Workspace runtime backend (`kube` for production, `memory` for dev/tests).
    #[arg(long, env = "ADB_RUNTIME", value_enum)]
    pub runtime: Option<RuntimeKind>,

    /// Lab only (`--dev-auth` with `--runtime memory`): write each started workspace's
    /// token to `<dir>/<workspace-id>/workspace_token`, where a pod's Secret mount would
    /// put it, so a `workspace-ctl` outside any pod can call the pod API.
    #[arg(long, env = "ADB_MEMORY_RUNTIME_DIR")]
    pub memory_runtime_dir: Option<PathBuf>,

    /// Public WebSocket URL returned in tunnel tickets (e.g. `wss://devbox.contoso.internal/api/v1/tunnel/ws`).
    #[arg(
        long,
        env = "ADB_TUNNEL_PUBLIC_WS_URL",
        default_value = "ws://127.0.0.1:8081/api/v1/tunnel/ws"
    )]
    pub tunnel_public_ws_url: String,

    /// Internal URL used by `--role tunnel` to POST heartbeats to `--role api`.
    #[arg(
        long,
        env = "ADB_API_INTERNAL_URL",
        default_value = "http://127.0.0.1:8080"
    )]
    pub api_internal_url: String,

    /// Internal URL used by `--role api` to POST revocations to `--role tunnel`.
    #[arg(
        long,
        env = "ADB_TUNNEL_INTERNAL_URL",
        default_value = "http://127.0.0.1:8081"
    )]
    pub tunnel_internal_url: String,

    /// Shared secret for signing tunnel tickets, pod workspace tokens, and dev JWTs.
    /// Required in non-dev mode.
    #[arg(long, env = "ADB_JWT_SECRET")]
    pub jwt_secret: Option<String>,

    /// Shared secret for `X-Internal-Secret` between `api` and `tunnel`.
    /// Required in non-dev mode.
    #[arg(long, env = "ADB_INTERNAL_SECRET")]
    pub internal_secret: Option<String>,

    /// Explicit opt-in flag enabling `X-Dev-User` / `X-Dev-Groups` and `StaticDevDirectory`.
    /// Must stay `false` in production.
    #[arg(long, env = "ADB_DEV_AUTH", default_value_t = false)]
    pub dev_auth: bool,

    /// Maximum simultaneously running workspaces per user.
    #[arg(long, env = "ADB_MAX_RUNNING_PER_USER", default_value_t = 2)]
    pub max_running_per_user: u32,

    /// Maximum total non-deleted workspaces (PVCs) per user.
    #[arg(long, env = "ADB_MAX_TOTAL_PER_USER", default_value_t = 5)]
    pub max_total_per_user: u32,

    /// Optional upstream base URL for stateless smart-HTTP Git pass-through.
    #[arg(long, env = "ADB_GIT_UPSTREAM_BASE_URL")]
    pub git_upstream_base_url: Option<String>,

    /// Optional upstream token injected by stateless smart-HTTP Git pass-through.
    #[arg(long, env = "ADB_GIT_UPSTREAM_TOKEN")]
    pub git_upstream_token: Option<String>,

    /// Optional OpenSSH ed25519 User CA private key file path.
    /// PORT: In production, source from Azure Key Vault / isolated signer secret.
    #[arg(long, env = "ADB_SSH_CA_KEY_PATH")]
    pub ssh_ca_key_path: Option<PathBuf>,

    /// Optional `agent-plugins` base URL for fetching digest-pinned skill archives.
    /// PORT: Configure workload identity (`Auth__Machines`) in production.
    #[arg(long, env = "ADB_SKILL_FETCHER_URL")]
    pub skill_fetcher_url: Option<String>,

    /// PORT: CSI storage class and single-pod support for new claims.
    #[arg(long, env = "ADB_STORAGE_CLASS")]
    pub storage_class: Option<String>,
    #[arg(long, env = "ADB_RWO_POD", default_value_t = false)]
    pub rwo_pod: bool,
    /// PORT: projected agent-plugins workload assertion on the API only.
    #[arg(long, env = "ADB_SKILL_FETCHER_TOKEN_FILE")]
    pub skill_fetcher_token_file: Option<PathBuf>,

    /// Optional container image for the `pod-init` initContainer.
    #[arg(
        long,
        env = "ADB_POD_INIT_IMAGE",
        default_value = "contoso.azurecr.io/agent-devbox/pod-init:latest"
    )]
    pub pod_init_image: String,

    /// Reconciler / lease reaper sweep interval in seconds.
    #[arg(long, env = "ADB_RECONCILE_INTERVAL_SECS", default_value_t = 30)]
    pub reconcile_interval_secs: u64,

    /// Background directory revocation sweep interval in seconds (plan default: 2-5 min).
    #[arg(
        long,
        env = "ADB_REVOCATION_SWEEP_INTERVAL_SECS",
        default_value_t = 120
    )]
    pub revocation_sweep_interval_secs: u64,

    /// Interval in seconds at which `--role tunnel` sends active session heartbeats to `api`.
    #[arg(long, env = "ADB_HEARTBEAT_INTERVAL_SECS", default_value_t = 300)]
    pub heartbeat_interval_secs: u64,

    /// Lease extension applied by each active tunnel heartbeat (minutes).
    #[arg(long, env = "ADB_HEARTBEAT_EXTENSION_MINUTES", default_value_t = 30)]
    pub heartbeat_extension_minutes: u32,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub directory: DirectoryConfig,
    pub role: Role,
    pub listen: SocketAddr,
    pub catalog: Option<PathBuf>,
    pub database_url: Option<String>,
    pub runtime: RuntimeKind,
    pub memory_runtime_dir: Option<PathBuf>,
    pub tunnel_public_ws_url: String,
    pub api_internal_url: String,
    pub tunnel_internal_url: String,
    pub jwt_secret: String,
    pub internal_secret: String,
    pub dev_auth: bool,
    pub max_running_per_user: u32,
    pub max_total_per_user: u32,
    pub git_upstream_base_url: Option<String>,
    pub git_upstream_token: Option<String>,
    pub ssh_ca_key_path: Option<PathBuf>,
    pub skill_fetcher_url: Option<String>,
    pub storage_class: Option<String>,
    pub rwo_pod: bool,
    pub skill_fetcher_token_file: Option<PathBuf>,
    pub pod_init_image: String,
    pub reconcile_interval_secs: u64,
    pub revocation_sweep_interval_secs: u64,
    pub heartbeat_interval_secs: u64,
    pub heartbeat_extension_minutes: u32,
    pub templates_dir: PathBuf,
    pub source: SourceConfig,
    pub portal_url: String,
    pub admin_group: Option<String>,
    pub approver_group: Option<String>,
    pub audience_directory: DirectoryKind,
    pub apps_prod_domain: Option<String>,
    pub apps_dev_domain: Option<String>,
    pub deployer_token_dev_file: Option<PathBuf>,
    pub deployer_token_prod_file: Option<PathBuf>,
    pub gateway_secret_file: Option<PathBuf>,
    pub gateway_unauthenticated: crate::apps::gateway::UnauthenticatedMode,
}

impl ServerConfig {
    pub fn from_args(args: CliArgs) -> anyhow::Result<Self> {
        if args.role == Role::All && !args.dev_auth {
            anyhow::bail!("combined role is development only");
        }
        if args.role == Role::Tunnel
            && (args.database_url.is_some()
                || args.ssh_ca_key_path.is_some()
                || args.directory.ldap_bind_password.is_some()
                || args.directory.entra_client_secret.is_some()
                || args.directory.entra_token_file.is_some()
                || args.skill_fetcher_token_file.is_some()
                || args.apps.has_api_only_settings())
        {
            anyhow::bail!("API credentials are forbidden on tunnel");
        }
        let listen = args.listen.unwrap_or_else(|| match args.role {
            Role::Tunnel => SocketAddr::from(([127, 0, 0, 1], 8081)),
            Role::Api | Role::All => SocketAddr::from(([127, 0, 0, 1], 8080)),
        });

        let runtime = args.runtime.unwrap_or({
            if args.dev_auth {
                RuntimeKind::Memory
            } else {
                RuntimeKind::Kube
            }
        });
        if args.memory_runtime_dir.is_some() && !(args.dev_auth && runtime == RuntimeKind::Memory) {
            anyhow::bail!("--memory-runtime-dir needs --dev-auth and --runtime memory");
        }

        let jwt_secret = match args.jwt_secret {
            Some(s) if !s.trim().is_empty() => s,
            _ if args.dev_auth => {
                let ephemeral = format!("dev-jwt-{}", uuid::Uuid::new_v4().simple());
                tracing::warn!(
                    "ADB_JWT_SECRET not set; using ephemeral secret because --dev-auth is enabled"
                );
                ephemeral
            }
            _ => anyhow::bail!(
                "--jwt-secret (ADB_JWT_SECRET) is required when --dev-auth is not enabled"
            ),
        };

        let internal_secret = match args.internal_secret {
            Some(s) if !s.trim().is_empty() => s,
            _ if args.dev_auth => {
                let ephemeral = format!("dev-internal-{}", uuid::Uuid::new_v4().simple());
                tracing::warn!(
                    "ADB_INTERNAL_SECRET not set; using ephemeral secret because --dev-auth is enabled"
                );
                ephemeral
            }
            _ => anyhow::bail!(
                "--internal-secret (ADB_INTERNAL_SECRET) is required when --dev-auth is not enabled"
            ),
        };

        if matches!(args.role, Role::Api | Role::All) && args.catalog.is_none() {
            anyhow::bail!("--catalog (ADB_CATALOG) is required for role `api` or `all`");
        }

        if args.max_running_per_user == 0 || args.max_total_per_user < args.max_running_per_user {
            anyhow::bail!(
                "invalid quota bounds: require 0 < max_running_per_user <= max_total_per_user"
            );
        }

        if args.git_upstream_base_url.is_some() != args.git_upstream_token.is_some() {
            anyhow::bail!(
                "--git-upstream-base-url and --git-upstream-token must be provided together"
            );
        }

        let source = args.apps.source_config()?;
        let portal_url = args.apps.portal_url.trim_end_matches('/').to_string();
        let (apps_prod_domain, apps_dev_domain) = args.apps.app_domains(&portal_url)?;
        let admin_group = match args.apps.admin_group.clone() {
            Some(group) => Some(group),
            None if args.dev_auth => Some(crate::auth::DEV_GROUP_ADMIN_ID.to_string()),
            None => None,
        };

        Ok(Self {
            templates_dir: args.apps.templates_dir.clone(),
            source,
            portal_url,
            admin_group,
            approver_group: args.apps.approver_group.clone(),
            audience_directory: args.apps.audience_directory.into(),
            apps_prod_domain,
            apps_dev_domain,
            deployer_token_dev_file: args.apps.deployer_token_dev_file.clone(),
            deployer_token_prod_file: args.apps.deployer_token_prod_file.clone(),
            gateway_secret_file: args.apps.gateway_secret_file.clone(),
            gateway_unauthenticated: args.apps.gateway_unauthenticated.into(),
            directory: args.directory,
            role: args.role,
            listen,
            catalog: args.catalog,
            database_url: args.database_url,
            runtime,
            memory_runtime_dir: args.memory_runtime_dir,
            tunnel_public_ws_url: args.tunnel_public_ws_url,
            api_internal_url: args.api_internal_url.trim_end_matches('/').to_string(),
            tunnel_internal_url: args.tunnel_internal_url.trim_end_matches('/').to_string(),
            jwt_secret,
            internal_secret,
            dev_auth: args.dev_auth,
            max_running_per_user: args.max_running_per_user,
            max_total_per_user: args.max_total_per_user,
            git_upstream_base_url: args
                .git_upstream_base_url
                .map(|s| s.trim_end_matches('/').to_string()),
            git_upstream_token: args.git_upstream_token,
            ssh_ca_key_path: args.ssh_ca_key_path,
            skill_fetcher_url: args
                .skill_fetcher_url
                .map(|s| s.trim_end_matches('/').to_string()),
            storage_class: args.storage_class,
            rwo_pod: args.rwo_pod,
            skill_fetcher_token_file: args.skill_fetcher_token_file,
            pod_init_image: args.pod_init_image,
            reconcile_interval_secs: args.reconcile_interval_secs.max(1),
            revocation_sweep_interval_secs: args.revocation_sweep_interval_secs.max(1),
            heartbeat_interval_secs: args.heartbeat_interval_secs.max(1),
            heartbeat_extension_minutes: args.heartbeat_extension_minutes.max(1),
        })
    }
}

#[test]
fn tunnel_rejects_api_secrets_and_storage_flags_reach_server_config() {
    let tunnel = ["server", "--role", "tunnel", "--dev-auth"];
    assert!(ServerConfig::from_args(CliArgs::parse_from(tunnel)).is_ok());
    for flag in [
        "--ssh-ca-key-path",
        "--database-url",
        "--skill-fetcher-token-file",
        "--entra-client-secret",
        "--ldap-bind-password",
        "--github-provisioning-key-path",
        "--github-content-key-path",
        "--source-local-dir",
    ] {
        let args = CliArgs::parse_from(tunnel.into_iter().chain([flag, "fixture"]));
        let err = ServerConfig::from_args(args).unwrap_err();
        assert_eq!(err.to_string(), "API credentials are forbidden on tunnel");
    }
    let api = CliArgs::parse_from([
        "server",
        "--dev-auth",
        "--role",
        "api",
        "--catalog",
        "envs.toml",
        "--storage-class",
        "example",
        "--rwo-pod",
    ]);
    let cfg = ServerConfig::from_args(api).unwrap();
    assert!(cfg.rwo_pod);
    assert_eq!(cfg.storage_class.as_deref(), Some("example"));
    assert_eq!(cfg.source, SourceConfig::Memory);
    assert_eq!(cfg.templates_dir, PathBuf::from("templates"));
}

#[test]
fn app_settings_reach_server_config_and_github_needs_every_value() {
    let tunnel = [
        "server",
        "--role",
        "tunnel",
        "--dev-auth",
        "--source",
        "memory",
    ];
    assert_eq!(
        ServerConfig::from_args(CliArgs::parse_from(tunnel))
            .unwrap_err()
            .to_string(),
        "API credentials are forbidden on tunnel"
    );
    let base = [
        "server",
        "--dev-auth",
        "--role",
        "api",
        "--catalog",
        "envs.toml",
    ];
    let partial = CliArgs::parse_from(base.into_iter().chain(["--source", "github"]));
    let err = ServerConfig::from_args(partial).unwrap_err().to_string();
    assert!(
        err.contains("--github-org") && err.contains("--pipeline-repo"),
        "{err}"
    );
    let full = CliArgs::parse_from(base.into_iter().chain([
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
        "https://devbox.contoso.internal/",
        "--audience-directory",
        "entra",
        "--approver-group",
        "approvers",
    ]));
    let cfg = ServerConfig::from_args(full).unwrap();
    match &cfg.source {
        SourceConfig::GitHub(gh) => {
            assert_eq!(gh.pipeline_workflow, "app-release.yml");
            assert_eq!(gh.pipeline_ref, "main");
            assert_eq!(gh.org, "contoso-apps");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(cfg.portal_url, "https://devbox.contoso.internal");
    assert_eq!(cfg.audience_directory, DirectoryKind::Entra);
    assert_eq!(cfg.approver_group.as_deref(), Some("approvers"));
    // The dev directory's seeded administrators administer a `--dev-auth` server.
    assert_eq!(
        cfg.admin_group.as_deref(),
        Some(crate::auth::DEV_GROUP_ADMIN_ID)
    );
    let local = CliArgs::parse_from(base.into_iter().chain(["--source", "local"]));
    assert!(ServerConfig::from_args(local).is_err());
}

#[test]
fn app_domains_stay_off_the_portal_and_tunnel_refuses_them() {
    let tunnel = ["server", "--role", "tunnel", "--dev-auth"];
    for flag in [
        "--apps-prod-domain",
        "--apps-dev-domain",
        "--deployer-token-dev-file",
        "--deployer-token-prod-file",
        "--gateway-secret-file",
    ] {
        let args = CliArgs::parse_from(tunnel.into_iter().chain([flag, "apps.example.net"]));
        assert_eq!(
            ServerConfig::from_args(args).unwrap_err().to_string(),
            "API credentials are forbidden on tunnel"
        );
    }
    let base = [
        "server",
        "--dev-auth",
        "--role",
        "api",
        "--catalog",
        "envs.toml",
        "--portal-url",
        "https://devbox.example.com",
    ];
    let ok = CliArgs::parse_from(base.into_iter().chain([
        "--apps-prod-domain",
        "Apps.Example.NET.",
        "--apps-dev-domain",
        "review.example.org",
        "--deployer-token-dev-file",
        "/run/secrets/dev-token",
        "--gateway-secret-file",
        "/run/secrets/gateway",
    ]));
    let cfg = ServerConfig::from_args(ok).unwrap();
    assert_eq!(
        cfg.gateway_unauthenticated,
        crate::apps::gateway::UnauthenticatedMode::Redirect
    );
    assert_eq!(cfg.apps_prod_domain.as_deref(), Some("apps.example.net"));
    assert_eq!(cfg.apps_dev_domain.as_deref(), Some("review.example.org"));
    assert_eq!(
        cfg.deployer_token_dev_file,
        Some(PathBuf::from("/run/secrets/dev-token"))
    );
    for (flag, domain) in [
        ("--apps-prod-domain", "devbox.example.com"),
        ("--apps-prod-domain", "example.com"),
        ("--apps-dev-domain", "apps.devbox.example.com"),
        ("--apps-dev-domain", "not a domain"),
        ("--apps-dev-domain", "localhost"),
    ] {
        let args = CliArgs::parse_from(base.into_iter().chain([flag, domain]));
        assert!(ServerConfig::from_args(args).is_err(), "{flag} {domain}");
    }
    let nginx = CliArgs::parse_from(
        base.into_iter()
            .chain(["--gateway-unauthenticated", "unauthorized"]),
    );
    assert_eq!(
        ServerConfig::from_args(nginx)
            .unwrap()
            .gateway_unauthenticated,
        crate::apps::gateway::UnauthenticatedMode::Unauthorized
    );
    let same = CliArgs::parse_from(base.into_iter().chain([
        "--apps-prod-domain",
        "apps.example.net",
        "--apps-dev-domain",
        "apps.example.net",
    ]));
    assert!(ServerConfig::from_args(same).is_err());
}

#[test]
fn the_memory_runtime_token_dir_is_lab_only() {
    let base = ["server", "--role", "api", "--catalog", "envs.toml"];
    let lab = CliArgs::parse_from(base.into_iter().chain([
        "--dev-auth",
        "--runtime",
        "memory",
        "--memory-runtime-dir",
        "/srv/lab/runtime",
    ]));
    assert_eq!(
        ServerConfig::from_args(lab).unwrap().memory_runtime_dir,
        Some(PathBuf::from("/srv/lab/runtime"))
    );
    for extra in [
        &[
            "--runtime",
            "memory",
            "--jwt-secret",
            "x",
            "--internal-secret",
            "y",
        ][..],
        &["--dev-auth", "--runtime", "kube"][..],
    ] {
        let args = CliArgs::parse_from(
            base.into_iter()
                .chain(extra.iter().copied())
                .chain(["--memory-runtime-dir", "/srv/lab/runtime"]),
        );
        assert_eq!(
            ServerConfig::from_args(args).unwrap_err().to_string(),
            "--memory-runtime-dir needs --dev-auth and --runtime memory"
        );
    }
}
