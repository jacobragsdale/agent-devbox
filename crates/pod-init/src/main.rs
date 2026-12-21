use std::path::PathBuf;
use std::process::ExitCode as StdExitCode;

use agent_devbox_pod_init::appctl::{run_app_ctl, AppAction};
use agent_devbox_pod_init::{
    format_workspace_summary, run_init, run_workspace_ctl_in, tools, AppWorkspace, InitConfig,
    PodApi, SkillInstallSpec, WorkspaceCtlAction, DEFAULT_HOST_KEY_PATH, DEFAULT_RUNTIME_DIR,
    DEFAULT_SKILLS_DIR, DEFAULT_SSH_PORT, DEFAULT_SSH_USER, DEFAULT_TOKEN_FILE,
    DEFAULT_USER_CA_PUBKEY_PATH, DEFAULT_WORK_DIR,
};
use agent_devbox_protocol::{PROJECT_ROOT, PROJECT_STATE_DIR};
use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "agent-devbox-pod",
    about = "In-pod init container helper and workspace-ctl CLI for agent-devbox"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Prepare workspace directories, locked-down sshd config, principals, and RO skills.
    Init(Box<InitArgs>),
    /// Manage the current workspace from inside the pod using the mounted workspace token.
    #[command(name = "workspace-ctl")]
    WorkspaceCtl(WorkspaceCtlArgs),
}

#[derive(Debug, Args)]
struct InitArgs {
    #[arg(long, env = "AGENT_DEVBOX_WORK_DIR", default_value = DEFAULT_WORK_DIR)]
    work_dir: PathBuf,

    #[arg(long, env = "AGENT_DEVBOX_RUNTIME_DIR", default_value = DEFAULT_RUNTIME_DIR)]
    runtime_dir: PathBuf,

    #[arg(long, env = "AGENT_DEVBOX_SKILLS_DIR", default_value = DEFAULT_SKILLS_DIR)]
    skills_dir: PathBuf,

    #[arg(
        long,
        env = "AGENT_DEVBOX_BIN_DIR",
        default_value = "/opt/agent-devbox/bin"
    )]
    bin_dir: PathBuf,

    #[arg(long, env = "AGENT_DEVBOX_WORKSPACE_ID")]
    workspace_id: String,

    #[arg(long, env = "AGENT_DEVBOX_GENERATION")]
    generation: u64,

    #[arg(long, env = "AGENT_DEVBOX_HOST_KEY_PATH", default_value = DEFAULT_HOST_KEY_PATH)]
    host_key_path: PathBuf,

    #[arg(
        long,
        env = "AGENT_DEVBOX_USER_CA_PUBKEY_PATH",
        default_value = DEFAULT_USER_CA_PUBKEY_PATH
    )]
    user_ca_pubkey_path: PathBuf,

    #[arg(long, env = "AGENT_DEVBOX_SSH_USER", default_value = DEFAULT_SSH_USER)]
    ssh_user: String,

    #[arg(long, env = "AGENT_DEVBOX_SSH_PORT", default_value_t = DEFAULT_SSH_PORT)]
    ssh_port: u16,

    #[arg(long, env = "AGENT_DEVBOX_POD_API_URL")]
    api_url: Option<String>,

    #[arg(long, env = "AGENT_DEVBOX_POD_TOKEN_FILE", default_value = DEFAULT_TOKEN_FILE)]
    token_file: PathBuf,

    /// Skill to fetch and verify (`<ns>/<name>=sha256:<64 hex>`). Repeatable.
    #[arg(long = "skill")]
    skills: Vec<String>,
}

#[derive(Debug, Args)]
struct WorkspaceCtlArgs {
    #[arg(long, global = true, env = "AGENT_DEVBOX_POD_API_URL")]
    api_url: Option<String>,

    #[arg(
        long,
        global = true,
        env = "AGENT_DEVBOX_POD_TOKEN_FILE",
        default_value = DEFAULT_TOKEN_FILE
    )]
    token_file: PathBuf,

    /// Project root of an app workspace.
    #[arg(
        long,
        global = true,
        env = "AGENT_DEVBOX_PROJECT_ROOT",
        default_value = PROJECT_ROOT
    )]
    project_root: PathBuf,

    /// Helper state (saved base, preview record and log). Never saved.
    #[arg(
        long,
        global = true,
        env = "AGENT_DEVBOX_STATE_DIR",
        default_value = PROJECT_STATE_DIR
    )]
    state_dir: PathBuf,

    #[command(subcommand)]
    action: WorkspaceCtlSubcommand,
}

#[derive(Debug, Subcommand)]
enum WorkspaceCtlSubcommand {
    /// Show current workspace status and lease expiration.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Extend the current workspace lease.
    Extend {
        #[arg(long)]
        minutes: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Request graceful stop of the current workspace (keeps PVC).
    Stop {
        #[arg(long)]
        json: bool,
    },
    /// Serve the line-delimited JSON tool protocol on stdin/stdout for the desktop adapter.
    ToolServer,
    /// Save, sync and check the app project in this workspace.
    App {
        #[command(subcommand)]
        action: AppSubcommand,
    },
}

#[derive(Debug, Subcommand)]
enum AppSubcommand {
    /// Show the saved base and whether the project has unsaved edits.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Save the whole project as a draft checkpoint.
    Save {
        #[arg(long)]
        message: Option<String>,
        /// Idempotency key. Reuse it to retry the same save.
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Replace the project with the saved draft.
    Sync {
        /// Discard edits that are not saved.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run the frozen-dependency check and the checks in devbox.toml.
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Fill an empty project from the saved draft.
    Hydrate {
        #[arg(long)]
        json: bool,
    },
}

fn parse_cli() -> Cli {
    let mut raw_args: Vec<String> = std::env::args().collect();
    // Allow invoking the binary via a symlink named `workspace-ctl`.
    if let Some(prog) = raw_args.first() {
        let is_ctl = std::path::Path::new(prog)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "workspace-ctl");
        if is_ctl && raw_args.get(1).map(String::as_str) != Some("workspace-ctl") {
            raw_args.insert(1, "workspace-ctl".to_string());
        }
    }
    Cli::parse_from(raw_args)
}

#[tokio::main]
async fn main() -> StdExitCode {
    match execute().await {
        Ok(code) => StdExitCode::from(code),
        Err(err) => {
            eprintln!("error: {err:#}");
            StdExitCode::from(1)
        }
    }
}

fn api_url_of(arg: Option<String>) -> Option<String> {
    arg.or_else(|| std::fs::read_to_string(PathBuf::from(DEFAULT_RUNTIME_DIR).join("api_url")).ok())
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
}

async fn execute() -> Result<u8> {
    let cli = parse_cli();
    match cli.command {
        Commands::Init(args) => {
            let skills = args
                .skills
                .iter()
                .map(|s| SkillInstallSpec::parse(s))
                .collect::<Result<Vec<_>>>()
                .context("invalid --skill argument")?;

            let cfg = InitConfig {
                work_dir: args.work_dir,
                runtime_dir: args.runtime_dir,
                skills_dir: args.skills_dir,
                bin_dir: args.bin_dir,
                workspace_id: args.workspace_id,
                generation: args.generation,
                host_key_path: args.host_key_path,
                user_ca_pubkey_path: args.user_ca_pubkey_path,
                ssh_user: args.ssh_user,
                ssh_port: args.ssh_port,
                api_url: args.api_url,
                token_file: args.token_file,
                skills,
            };

            let summary = run_init(&cfg).await?;
            let hydrated = match &summary.hydrated {
                Some(outcome) => serde_json::to_string(outcome)?,
                None => "skipped".to_string(),
            };
            println!(
                "initialized workspace layout={} principal={} sshd_config={} skills={} project={}",
                summary.repo_dir.display(),
                summary.principal,
                summary.sshd_config_path.display(),
                summary.installed_skills.len(),
                hydrated
            );
            Ok(0)
        }
        Commands::WorkspaceCtl(args) => {
            let (action, json_output) = match args.action {
                WorkspaceCtlSubcommand::Status { json } => (WorkspaceCtlAction::Status, json),
                WorkspaceCtlSubcommand::Extend { minutes, json } => {
                    (WorkspaceCtlAction::Extend { minutes }, json)
                }
                WorkspaceCtlSubcommand::Stop { json } => (WorkspaceCtlAction::Stop, json),
                WorkspaceCtlSubcommand::ToolServer => {
                    let ws = app_workspace(
                        args.api_url,
                        &args.token_file,
                        args.project_root,
                        args.state_dir,
                    )?;
                    tools::serve_stdio(ws).await?;
                    return Ok(0);
                }
                WorkspaceCtlSubcommand::App { action } => {
                    let ws = app_workspace(
                        args.api_url,
                        &args.token_file,
                        args.project_root,
                        args.state_dir,
                    )?;
                    return run_app(ws, action).await;
                }
            };

            let url = api_url_of(args.api_url).context("missing pod API URL")?;
            let outcome =
                run_workspace_ctl_in(&url, &args.token_file, action, &args.project_root).await?;
            if json_output {
                println!("{}", serde_json::to_string_pretty(&outcome.raw_json)?);
            } else if let Some(ws) = &outcome.workspace {
                print!("{}", format_workspace_summary(ws));
            } else if let Some(err) = &outcome.error {
                eprintln!("error ({:?}): {}", err.code, err.message);
                if let Some(hint) = &err.hint {
                    eprintln!("hint: {hint}");
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&outcome.raw_json)?);
            }
            Ok(outcome.exit_code as u8)
        }
    }
}

fn app_workspace(
    api_url: Option<String>,
    token_file: &std::path::Path,
    project_root: PathBuf,
    state_dir: PathBuf,
) -> Result<AppWorkspace> {
    let api = match api_url_of(api_url) {
        Some(url) => Some(PodApi::new(&url, token_file)?),
        None => {
            eprintln!("note: no pod API URL; save, sync and hydrate are unavailable");
            None
        }
    };
    Ok(AppWorkspace::new(project_root, state_dir, api))
}

async fn run_app(ws: AppWorkspace, action: AppSubcommand) -> Result<u8> {
    let (action, json) = match action {
        AppSubcommand::Status { json } => (AppAction::Status, json),
        AppSubcommand::Save {
            message,
            request_id,
            json,
        } => (
            AppAction::Save {
                message,
                request_id,
            },
            json,
        ),
        AppSubcommand::Sync { force, json } => (AppAction::Sync { force }, json),
        AppSubcommand::Check { json } => (AppAction::Check, json),
        AppSubcommand::Hydrate { json } => (AppAction::Hydrate, json),
    };
    let outcome = run_app_ctl(&ws, action).await;
    if json {
        println!("{}", serde_json::to_string_pretty(&outcome.json)?);
    } else if outcome.is_error {
        eprintln!("{}", outcome.text);
    } else {
        print!("{}", outcome.text);
    }
    Ok(outcome.exit_code)
}
