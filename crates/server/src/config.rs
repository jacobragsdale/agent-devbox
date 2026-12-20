use std::net::SocketAddr;
use std::path::PathBuf;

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
                || args.skill_fetcher_token_file.is_some())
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

        Ok(Self {
            directory: args.directory,
            role: args.role,
            listen,
            catalog: args.catalog,
            database_url: args.database_url,
            runtime,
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
}
