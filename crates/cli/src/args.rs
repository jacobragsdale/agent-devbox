use clap::{Parser, Subcommand};

/// PORT: Replace with the deployed corporate control-plane URL.
pub const DEFAULT_SERVER_URL: &str = "https://devbox.contoso.internal";

#[derive(Debug, Parser)]
#[command(
    name = "agent-devbox",
    version,
    about = "Create, share, publish and roll back small internal web apps"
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

    /// HTTP timeout in seconds.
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
    /// Check the address, the proxy, sign-in and that the service answers.
    Doctor,
    /// Show who you are signed in as and your groups.
    Whoami,
    /// List the environments apps can be made in, and check your access.
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },
    /// Create, list, inspect and restore apps.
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
}

#[derive(Debug, Subcommand)]
pub enum EnvCommand {
    /// List available SBU environments.
    List,
    /// Check live directory group access for an environment (`<sbu>/<name>`).
    Check {
        /// Environment identifier (`<sbu>/<name>`).
        id: String,
    },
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
    /// Compare the database with stamped repositories and deployments (after a restore).
    Reconcile {
        /// The database was restored from a backup: also suspend every grant until its owner
        /// reconfirms it and invalidate every outstanding confirmation.
        #[arg(long)]
        after_restore: bool,
    },
}
