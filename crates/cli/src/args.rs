use clap::{Args, Parser, Subcommand, ValueEnum};

/// PORT: Replace with the deployed corporate control-plane URL.
pub const DEFAULT_SERVER_URL: &str = "https://devbox.contoso.internal";

#[derive(Debug, Parser)]
#[command(
    name = "agent-devbox",
    version,
    about = "On-demand isolated Linux devboxes accessed over Remote-SSH"
)]
pub struct Cli {
    /// Emit structured JSON Envelope output to stdout.
    #[arg(long, global = true)]
    pub json: bool,

    /// Control-plane base URL.
    #[arg(
        long,
        global = true,
        env = "AGENT_DEVBOX_URL",
        default_value = DEFAULT_SERVER_URL
    )]
    pub url: String,

    /// HTTP / wait timeout in seconds.
    #[arg(long, global = true, default_value_t = 30)]
    pub timeout: u64,

    /// Show what mutating commands would do without changing remote or local state.
    #[arg(long, global = true)]
    pub dry_run: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check config, proxy, TLS/API reachability, OpenSSH, editors, and SSH dir permissions.
    Doctor,
    /// Show authenticated identity, resolved groups, and workspace quota.
    Whoami,
    /// Browse and check access to SBU environments.
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },
    /// Create, list, inspect, extend, stop, or remove workspaces.
    Ws {
        #[command(subcommand)]
        command: WsCommand,
    },
    /// Ensure workspace is running, configure isolated SSH + cert, and open editor.
    Open(OpenArgs),
    /// Internal Match-exec helper that synchronously refreshes an OpenSSH user certificate.
    #[command(hide = true)]
    SshCert {
        /// Opaque host alias (`adb-<workspace_id>`).
        host_alias: String,
    },
    /// Internal ProxyCommand helper that relays stdin/stdout over an HTTPS WebSocket tunnel.
    #[command(hide = true)]
    SshProxy {
        /// Opaque host alias (`adb-<workspace_id>`).
        host_alias: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnvCommand {
    /// List available SBU environments.
    List,
    /// Show detailed catalog entry for an environment (`<sbu>/<name>`).
    Show {
        /// Environment identifier (`<sbu>/<name>`).
        id: String,
    },
    /// Check live directory group access for an environment (`<sbu>/<name>`).
    Check {
        /// Environment identifier (`<sbu>/<name>`).
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum WsCommand {
    /// Create or wake a workspace.
    Up(WsUpArgs),
    /// List your workspaces and quota summary.
    List,
    /// Show details for a workspace by name or ID.
    Show {
        /// Workspace name or opaque ID.
        name_or_id: String,
    },
    /// Extend a workspace's lease.
    Extend {
        /// Workspace name or opaque ID.
        name_or_id: String,
        /// Additional minutes requested (clamped by environment max lease).
        #[arg(long)]
        minutes: Option<u32>,
    },
    /// Replace the image with the catalog version, retaining /work.
    Upgrade { name_or_id: String },
    /// Stop a running workspace (scales StatefulSet to 0, keeps PVC).
    Stop {
        /// Workspace name or opaque ID.
        name_or_id: String,
    },
    /// Permanently delete a workspace and its PVC.
    Rm {
        /// Workspace name or opaque ID.
        name_or_id: String,
        /// Required confirmation flag to delete the workspace and PVC.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct WsUpArgs {
    /// Environment identifier (`<sbu>/<name>`).
    #[arg(long)]
    pub env: String,
    /// Workspace name (1-32 lowercase alphanumeric + hyphens).
    #[arg(long)]
    pub name: String,
    /// Optional Git repository URL to record for the workspace.
    #[arg(long)]
    pub repo_url: Option<String>,
    /// Wait until workspace status is `running` (default: true).
    #[arg(
        long,
        default_value_t = true,
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    pub wait: bool,
    /// Return immediately without waiting for `running` status.
    #[arg(long)]
    pub no_wait: bool,
}

impl WsUpArgs {
    pub fn should_wait(&self) -> bool {
        self.wait && !self.no_wait
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EditorChoice {
    Cursor,
    Code,
    Ssh,
    None,
}

#[derive(Debug, Args)]
pub struct OpenArgs {
    /// Workspace name or opaque ID.
    pub name_or_id: String,
    /// Editor or transport to open once ready.
    #[arg(long, value_enum, default_value_t = EditorChoice::Cursor)]
    pub editor: EditorChoice,
    /// Prepare SSH config/cert and ensure workspace is running without launching an editor.
    #[arg(long)]
    pub no_launch: bool,
    /// Manage the editor's SSH configFile yourself.
    #[arg(long)]
    pub no_ssh_include: bool,
}
