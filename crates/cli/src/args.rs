use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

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

/// Which app. Inside an app's folder it can be left out.
#[derive(Debug, Args)]
pub struct AppArg {
    /// The app's short name. Left out inside the app's folder.
    #[arg(value_name = "APP")]
    pub app: Option<String>,
    #[arg(long = "app", value_name = "APP", hide = true, conflicts_with = "app")]
    pub app_option: Option<String>,
}

/// The same, for commands whose own words are something else.
#[derive(Debug, Args)]
pub struct AppOption {
    /// The app's short name. Left out inside the app's folder.
    #[arg(long, value_name = "APP")]
    pub app: Option<String>,
}

impl From<AppOption> for AppArg {
    fn from(o: AppOption) -> Self {
        Self {
            app: o.app,
            app_option: None,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the apps, or those that match some words.
    List { words: Vec<String> },
    /// Make a new app and put its files in a new folder.
    Create {
        /// A short name, such as "Milestone tracker".
        name: String,
        /// One sentence on what the app is for.
        #[arg(long)]
        purpose: String,
        /// Where to make it (`<unit>/<name>`). Needed only when you can use more than one.
        #[arg(long)]
        env: Option<String>,
        /// Folder for the files. By default, a new one with the app's short name.
        #[arg(long)]
        folder: Option<PathBuf>,
    },
    /// Get an app's files, or bring newer saved work into this folder.
    Pull {
        #[command(flatten)]
        app: AppArg,
        /// Folder for the files. By default, a new one with the app's short name.
        #[arg(long)]
        folder: Option<PathBuf>,
    },
    /// Save this folder, run it, check it and show the result.
    Push {
        /// What changed, in the person's words.
        #[arg(short, long)]
        message: Option<String>,
    },
    /// What state an app is in, and what to do next.
    Status {
        #[command(flatten)]
        app: AppArg,
    },
    /// Let people open the app, once a person confirms it in a browser.
    Share {
        /// Email addresses. For a published app, also groups.
        #[arg(required = true, num_args = 1..)]
        people: Vec<String>,
        #[command(flatten)]
        app: AppOption,
        /// For a published app: show the newest saved version instead.
        #[arg(long)]
        review: bool,
    },
    /// Stop people from opening the app, at once.
    Unshare {
        #[arg(required = true, num_args = 1..)]
        people: Vec<String>,
        #[command(flatten)]
        app: AppOption,
    },
    /// Who can open the app.
    Viewers {
        #[command(flatten)]
        app: AppArg,
    },
    /// Make the newest saved version the live one, once a person confirms it in a browser.
    Publish {
        #[command(flatten)]
        app: AppArg,
    },
    /// Return the live app to an earlier release, once a person confirms it in a browser.
    Rollback {
        #[command(flatten)]
        app: AppArg,
        /// Release to return to. By default, the one before.
        #[arg(long)]
        to: Option<u32>,
    },
    /// Saved versions, newest first.
    History {
        #[command(flatten)]
        app: AppArg,
    },
    /// Make an earlier saved version the newest one. Nothing is deleted.
    Restore {
        /// A version from `history`.
        version: String,
        #[command(flatten)]
        app: AppOption,
    },
    /// Check the address, the proxy, sign-in and that the service answers.
    Doctor,
    /// Show who you are signed in as and your groups.
    Whoami,
    /// Administrator commands for managed apps.
    #[command(hide = true)]
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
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
