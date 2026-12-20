use std::path::PathBuf;
use std::process::ExitCode as StdExitCode;

use agent_devbox_pod_init::{
    format_workspace_summary, run_init, run_workspace_ctl, InitConfig, SkillInstallSpec,
    WorkspaceCtlAction, DEFAULT_HOST_KEY_PATH, DEFAULT_RUNTIME_DIR, DEFAULT_SKILLS_DIR,
    DEFAULT_SSH_PORT, DEFAULT_SSH_USER, DEFAULT_TOKEN_FILE, DEFAULT_USER_CA_PUBKEY_PATH,
    DEFAULT_WORK_DIR,
};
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
            println!(
                "initialized workspace layout={} principal={} sshd_config={} skills={}",
                summary.repo_dir.display(),
                summary.principal,
                summary.sshd_config_path.display(),
                summary.installed_skills.len()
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
            };

            let url = match args.api_url {
                Some(url) => url,
                None => std::fs::read_to_string(PathBuf::from(DEFAULT_RUNTIME_DIR).join("api_url"))
                    .context("missing pod API URL")?,
            };
            let outcome = run_workspace_ctl(url.trim(), &args.token_file, action).await?;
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
