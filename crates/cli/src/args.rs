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
    /// Managed apps: create, open, save, check, preview, history, restore, stop.
    App {
        #[command(subcommand)]
        command: AppCommand,
    },
    /// Build a saved version and serve it on a private review address.
    Deploy {
        #[command(subcommand)]
        command: DeployCommand,
    },
    /// Ask to publish or roll back production (the owner confirms in a browser).
    Release {
        #[command(subcommand)]
        command: ReleaseCommand,
    },
    /// See, check, grant and revoke who can open an app.
    Access {
        #[command(subcommand)]
        command: AccessCommand,
    },
    /// Check a browser confirmation. Confirming happens only on its page.
    Confirm {
        #[command(subcommand)]
        command: ConfirmCommand,
    },
    /// Administrator commands for managed apps.
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
    /// Run the stdio MCP server that desktop agents use to edit apps.
    Mcp,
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

#[derive(Debug, Subcommand)]
pub enum AppCommand {
    /// Create an app from a template (safe to retry with the same --request-id).
    Create {
        /// Display name.
        #[arg(long)]
        name: String,
        /// One sentence on what the app is for.
        #[arg(long)]
        purpose: String,
        /// Environment identifier (`<sbu>/<name>`).
        #[arg(long)]
        env: String,
        /// Stable URL slug (derived from the name when omitted).
        #[arg(long)]
        slug: Option<String>,
        /// Template name (the server default when omitted).
        #[arg(long)]
        template: Option<String>,
        /// Idempotency key; generated when omitted and printed with --json.
        #[arg(long)]
        request_id: Option<String>,
    },
    /// List apps you can see.
    List {
        /// Filter by name or slug.
        #[arg(long)]
        query: Option<String>,
    },
    /// Everything needed to resume an app, with the next useful step.
    Status { app: String },
    /// Take (or renew) this terminal's writer session and start the workspace.
    Open {
        app: String,
        /// Replace another chat's writer session; its SSH connection is cut first.
        #[arg(long)]
        take_over: bool,
    },
    /// Save the workspace files as a draft checkpoint.
    Save {
        app: String,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Run the template's checks in the workspace.
    Check { app: String },
    /// Start (or stop) the development preview in the workspace.
    Preview {
        app: String,
        /// Stop the preview instead of starting it.
        #[arg(long, conflicts_with = "forward")]
        stop: bool,
        /// Keep running and forward the preview to 127.0.0.1 here until Ctrl-C.
        #[arg(long)]
        forward: bool,
    },
    /// List draft checkpoints, newest first.
    History {
        app: String,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Make an earlier checkpoint the draft head (history is appended, not rewritten).
    Restore {
        app: String,
        commit: String,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Save, then stop the workspace (the disk and the live app are kept).
    Stop {
        app: String,
        /// Message for the save made before stopping.
        #[arg(long)]
        message: Option<String>,
    },
    /// Replace the workspace files with the saved draft (after a restore or rollback).
    Sync {
        app: String,
        /// Discard unsaved edits in the workspace.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum DeployCommand {
    /// Build a saved commit (default: the draft head) and serve it for review.
    Dev {
        app: String,
        #[arg(long)]
        commit: Option<String>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Show a release (default: the newest).
    Status {
        app: String,
        #[arg(long)]
        release: Option<u32>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ReleaseCommand {
    /// Ask to publish a release; the owner confirms in a browser before anything changes.
    Request {
        app: String,
        number: u32,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Ask to return production to an earlier release; the owner confirms in a browser.
    Rollback {
        app: String,
        /// Release to return to (default: the previous healthy one).
        #[arg(long)]
        to: Option<u32>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// List releases.
    History { app: String },
}

#[derive(Debug, Subcommand)]
pub enum AccessCommand {
    /// List the owner and every viewer grant.
    List { app: String },
    /// Check whether a person or group can open the app, and why.
    Check {
        app: String,
        principal: String,
        /// Check a review release instead of production.
        #[arg(long)]
        review: Option<u32>,
    },
    /// Add viewers (takes effect after confirmation in a browser).
    Grant {
        app: String,
        #[arg(required = true, num_args = 1..)]
        principals: Vec<String>,
        /// Grant access to one review release instead of production.
        #[arg(long)]
        review: Option<u32>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Remove viewers at once.
    Revoke {
        app: String,
        #[arg(required = true, num_args = 1..)]
        principals: Vec<String>,
        #[arg(long)]
        review: Option<u32>,
        #[arg(long)]
        request_id: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfirmCommand {
    /// Show whether a confirmation is pending, confirmed, rejected or expired.
    Status { id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HeldActionArg {
    Discard,
    Extend,
    Return,
}

#[derive(Debug, Subcommand)]
pub enum AdminCommand {
    /// List every app.
    Apps,
    /// Pause an app: deny every viewer and stop serving.
    Pause {
        app: String,
        #[arg(long)]
        reason: String,
    },
    /// Resume a paused app.
    Resume { app: String },
    /// List disks held because they may contain unsaved work.
    Held,
    /// Discard, extend or return a held disk.
    HeldRelease {
        workspace_id: String,
        #[arg(long, value_enum)]
        action: HeldActionArg,
        /// Days to extend by (with --action extend).
        #[arg(long)]
        days: Option<u32>,
        #[arg(long)]
        reason: String,
    },
    /// Compare the database with stamped repositories and deployments (after a restore).
    Reconcile {
        /// The database was restored from a backup: also suspend every grant until its owner
        /// reconfirms it and invalidate every outstanding confirmation.
        #[arg(long)]
        after_restore: bool,
    },
}
