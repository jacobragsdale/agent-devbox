//! Command dispatch, output, and the workspace verbs.

use std::path::Path;

use agent_devbox_protocol::{
    Envelope, ErrorCode, ExitCode, WorkspaceDesiredState, WorkspaceRuntimeStatus, WorkspaceView,
    MAX_STDOUT_BYTES,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::args::{Cli, Command, EditorChoice, EnvCommand, OpenArgs, WsCommand};
use crate::client::{editor_session_from_env, ApiClient};
use crate::config::{parse_host_alias, resolve_state_dir, AuthMode};
use crate::doctor::{run_doctor, CheckStatus, DoctorReport};
use crate::error::{CliError, CliResult};
use crate::explain::explain_cli;
use crate::ops::{self, Change};
use crate::output::{emit_json, write_stderr_line, write_stdout_line};
use crate::proxy::run_ssh_proxy;
use crate::ssh::{
    ensure_keypair, format_ssh_command, is_cached_cert_fresh, launch_editor, write_cert_atomic,
    CERT_MIN_REMAINING_SECS,
};
use crate::workspace::{current_exe, prepare_ssh, wait_for_running};

/// What every verb needs: where to ask and how to answer.
pub struct Ctx<'a> {
    pub client: &'a ApiClient,
    pub state_dir: &'a Path,
    pub json: bool,
    pub dry_run: bool,
}

/// A verb's text for a person, and the next useful step (`next_action` with `--json`).
pub type Said = (String, Option<String>);

impl Ctx<'_> {
    pub fn emit<T: Serialize>(&self, data: &T, human: impl FnOnce(&T) -> String) -> CliResult<()> {
        if self.json {
            emit_json(&Envelope::ok(data), self.state_dir)
        } else {
            write_stdout_line(&bound_plain(human(data)))
        }
    }

    /// Emits a read-only answer.
    pub fn show<T: Serialize>(
        &self,
        data: &T,
        human: impl FnOnce(&T) -> String,
    ) -> CliResult<ExitCode> {
        self.emit(data, human)?;
        Ok(ExitCode::Ok)
    }

    /// Prints the request with `--dry-run`, else sends it.
    pub async fn send<T: Serialize + DeserializeOwned>(
        &self,
        change: &Change<T>,
    ) -> CliResult<Option<T>> {
        if !self.dry_run {
            return change.send(self.client).await.map(Some);
        }
        let plan = json!({
            "dry_run": true,
            "action": change.action,
            "method": change.method.as_str(),
            "path": change.path,
            "body": change.body,
        });
        self.emit(&plan, |_| {
            format!("dry-run: would {} {}", change.method, change.path)
        })?;
        Ok(None)
    }

    /// Sends a change and emits its answer with the request ID and the next step.
    pub async fn change<T: Serialize + DeserializeOwned>(
        &self,
        change: Change<T>,
        say: impl FnOnce(&T) -> Said,
    ) -> CliResult<ExitCode> {
        let Some(answer) = self.send(&change).await? else {
            return Ok(ExitCode::Ok);
        };
        let (mut text, next) = say(&answer);
        let mut data = change.answer_json(&answer);
        if let (Some(next), Value::Object(map)) = (next, &mut data) {
            text.push_str(&format!("\nnext: {next}"));
            map.insert("next_action".into(), json!(next));
        }
        self.show(&data, |_| text)
    }
}

/// Plain output follows the same 12 KB bound as JSON.
fn bound_plain(mut text: String) -> String {
    const NOTE: &str = "\n... output truncated; use --json for the full result";
    if text.len() <= MAX_STDOUT_BYTES {
        return text;
    }
    let mut cut = MAX_STDOUT_BYTES - NOTE.len();
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push_str(NOTE);
    text
}

/// Executes the parsed CLI command and returns the exact process `ExitCode`.
pub async fn dispatch(cli: Cli) -> ExitCode {
    let state_dir = match resolve_state_dir() {
        Ok(dir) => dir,
        Err(err) => return report_error(cli.json, None, err),
    };
    let client = match ApiClient::new(&cli.url, cli.timeout, AuthMode::from_env()) {
        Ok(c) => c,
        Err(err) => return report_error(cli.json, Some(&state_dir), err),
    };
    let ctx = Ctx {
        client: &client,
        state_dir: &state_dir,
        json: cli.json,
        dry_run: cli.dry_run,
    };
    let result = match cli.command {
        // Internal commands have strict stdout contracts (silent, raw SSH bytes, or protocol
        // messages only), so their errors never go there as JSON.
        Command::SshCert { host_alias } => {
            return internal(cmd_ssh_cert(&client, &state_dir, &host_alias).await)
        }
        Command::SshProxy { host_alias } => {
            return internal(run_ssh_proxy(&client, &host_alias).await)
        }
        Command::Mcp => return crate::mcp::run_stdio(client, state_dir).await,
        Command::Doctor => cmd_doctor(&ctx).await,
        Command::Whoami => cmd_whoami(&ctx).await,
        Command::Env { command } => cmd_env(&ctx, command).await,
        Command::Ws { command } => cmd_ws(&ctx, command).await,
        Command::Open(args) => cmd_open(&ctx, args).await,
        Command::App { command } => crate::apps::cmd_app(&ctx, command).await,
        Command::Deploy { command } => crate::apps::cmd_deploy(&ctx, command).await,
        Command::Release { command } => crate::apps::cmd_release(&ctx, command).await,
        Command::Access { command } => crate::apps::cmd_access(&ctx, command).await,
        Command::Confirm { command } => crate::apps::cmd_confirm(&ctx, command).await,
        Command::Admin { command } => crate::apps::cmd_admin(&ctx, command).await,
    };
    match result {
        Ok(code) => code,
        Err(err) => report_error(cli.json, Some(&state_dir), explain_cli(err)),
    }
}

fn internal(result: CliResult<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::Ok,
        Err(err) => report_error(false, None, err),
    }
}

fn report_error(json_mode: bool, state_dir: Option<&Path>, err: CliError) -> ExitCode {
    let code = err.exit_code();
    if !json_mode {
        write_stderr_line(&format_plain_error(&err));
        return code;
    }
    let envelope: Envelope<Value> = err.into_envelope();
    let written = match state_dir {
        Some(dir) => emit_json(&envelope, dir),
        None => write_stdout_line(&serde_json::to_string_pretty(&envelope).unwrap_or_default()),
    };
    if let Err(io_err) = written {
        write_stderr_line(&format_plain_error(&io_err));
    }
    code
}

fn format_plain_error(err: &CliError) -> String {
    let mut text = match err.detail("reason") {
        Some(reason) => format!("error ({reason}): {}", err.message),
        None => format!("error: {}", err.message),
    };
    if let Some(hint) = &err.hint {
        text.push_str(&format!("\nhint: {hint}"));
    }
    if let Some(id) = err.detail("request_id") {
        text.push_str(&format!(
            "\nrequest_id: {id} (add --request-id {id} to retry this same change)"
        ));
    }
    text
}

async fn cmd_doctor(ctx: &Ctx<'_>) -> CliResult<ExitCode> {
    let report = run_doctor(ctx.client, ctx.state_dir).await;
    ctx.emit(&report, format_doctor)?;
    Ok(if report.overall_ok {
        ExitCode::Ok
    } else {
        ExitCode::SetupOrAccess
    })
}

fn format_doctor(r: &DoctorReport) -> String {
    let mut lines = Vec::new();
    for c in &r.checks {
        let tag = match c.status {
            CheckStatus::Ok => "[OK]",
            CheckStatus::Warn => "[WARN]",
            CheckStatus::Fail => "[FAIL]",
        };
        lines.push(format!("{tag:6} {:20} {}", c.name, c.detail));
        if let Some(hint) = &c.hint {
            lines.push(format!("       hint: {hint}"));
        }
    }
    lines.push(format!(
        "overall: {}",
        if r.overall_ok { "ok" } else { "issues found" }
    ));
    lines.join("\n")
}

async fn cmd_whoami(ctx: &Ctx<'_>) -> CliResult<ExitCode> {
    let me = ctx.client.whoami().await?;
    ctx.show(&me, |m| {
        let groups = m
            .groups
            .iter()
            .map(|g| g.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{} ({})\nprincipal_id: {}\ngroups: {}\nquota: running {}/{}, total {}/{}",
            m.display_name,
            m.upn,
            m.principal_id,
            if groups.is_empty() { "none" } else { &groups },
            m.quota.running_workspaces,
            m.quota.max_running_workspaces,
            m.quota.total_workspaces,
            m.quota.max_total_workspaces
        )
    })
}

async fn cmd_env(ctx: &Ctx<'_>, command: EnvCommand) -> CliResult<ExitCode> {
    match command {
        EnvCommand::List => ctx.show(&ctx.client.env_list().await?, |l| {
            if l.envs.is_empty() {
                return "no environments available".to_string();
            }
            l.envs
                .iter()
                .map(|e| format!("{}  {} ({:?})", e.id, e.name, e.data_tier))
                .collect::<Vec<_>>()
                .join("\n")
        }),
        EnvCommand::Show { id } => ctx.show(&ctx.client.env_show(&id).await?, |r| {
        let e = &r.env;
        format!(
            "{} — {}\n{}\nimage: {}\nnamespace: {}\ndata: {:?} / {:?} (owner: {})\npackages: {}\nruntime: {} cpu, {}, {}Gi disk, lease {}m (max {}m)",
            e.id,
            e.name,
            e.description,
            e.image,
            e.namespace,
            e.data.tier,
            e.data.classification,
            e.data.owner,
            e.packages.join(", "),
            e.runtime.cpu,
            e.runtime.memory,
            e.runtime.disk_gb,
            e.runtime.default_lease_minutes,
            e.runtime.max_lease_minutes
        )
        }),
        EnvCommand::Check { id } => {
            let resp = ctx.client.env_check(&id).await?;
            ctx.emit(&resp, |r| {
        if r.allowed {
            format!("{}: allowed", r.env_id)
        } else {
            let missing = r
                .missing_groups
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{}: denied\nmissing_groups: {}\nrequest_url: {}\ninstructions: {}",
                r.env_id, missing, r.request_url, r.request_instructions
            )
        }
            })?;
            // Exit 3 (SetupOrAccess) on denial while still printing full JSON/text details.
            Ok(if resp.allowed {
                ExitCode::Ok
            } else {
                ExitCode::SetupOrAccess
            })
        }
    }
}

fn said_workspace(ws: &WorkspaceView) -> Said {
    (format_workspace(ws), None)
}

async fn cmd_ws(ctx: &Ctx<'_>, command: WsCommand) -> CliResult<ExitCode> {
    match command {
        WsCommand::Up(args) => {
            let wait = args.should_wait();
            let change = ops::ws_up(args.env, args.name, args.repo_url)?;
            let Some(mut up) = ctx.send(&change).await? else {
                return Ok(ExitCode::Ok);
            };
            if wait && up.workspace.status != WorkspaceRuntimeStatus::Running {
                up.workspace =
                    wait_for_running(ctx.client, &up.workspace.id, ctx.client.timeout()).await?;
            }
            ctx.show(&up, |r| {
                format!(
                    "{} ({}) env={} status={:?} created={}",
                    r.workspace.name,
                    r.workspace.id,
                    r.workspace.env_id,
                    r.workspace.status,
                    r.created
                )
            })
        }
        WsCommand::List => ctx.show(&ctx.client.ws_list().await?, |r| {
            let mut lines = Vec::new();
            for ws in &r.workspaces {
                let drift = if ws.image_drift { " [drift]" } else { "" };
                lines.push(format!(
                    "{}  {}  {}  {:?}{drift}",
                    ws.id, ws.name, ws.env_id, ws.status
                ));
            }
            lines.push(format!(
                "quota: running {}/{}, total {}/{}",
                r.quota.running_workspaces,
                r.quota.max_running_workspaces,
                r.quota.total_workspaces,
                r.quota.max_total_workspaces
            ));
            lines.join("\n")
        }),
        WsCommand::Show { name_or_id } => {
            ctx.show(&ctx.client.ws_show(&name_or_id).await?, format_workspace)
        }
        WsCommand::Extend {
            name_or_id,
            minutes,
        } => {
            ctx.change(ops::ws_extend(&name_or_id, minutes)?, said_workspace)
                .await
        }
        WsCommand::Upgrade { name_or_id } => {
            let Some(result) = ctx.send(&ops::ws_upgrade(&name_or_id)?).await? else {
                return Ok(ExitCode::Ok);
            };
            // Match exec must not reuse a still-fresh certificate from the old generation.
            let alias = &result.workspace.host_alias;
            parse_host_alias(alias)?;
            let path = crate::config::ssh_cert_path(ctx.state_dir, alias);
            if let Err(err) = std::fs::remove_file(path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(CliError::with_hint(
                        ErrorCode::SetupRequired,
                        format!("upgraded but could not clear the old certificate: {err}"),
                        format!("Run: agent-devbox open {name_or_id}"),
                    ));
                }
            }
            ctx.show(&result, |r| format_workspace(&r.workspace))
        }
        WsCommand::Stop { name_or_id } => {
            ctx.change(ops::ws_stop(&name_or_id)?, said_workspace).await
        }
        WsCommand::Rm { name_or_id, yes } => {
            if !yes {
                return Err(CliError::with_hint(
                    ErrorCode::InvalidInput,
                    format!("refusing to delete workspace `{name_or_id}` without --yes"),
                    format!("Re-run with: agent-devbox ws rm {name_or_id} --yes"),
                ));
            }
            ctx.change(ops::ws_rm(&name_or_id)?, |r| {
                (format!("deleted {} ({})", r.name, r.id), None)
            })
            .await
        }
    }
}

fn format_workspace(ws: &WorkspaceView) -> String {
    let stop = ws
        .stop_at
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "-".to_string());
    let hard = ws
        .hard_end
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "-".to_string());
    format!(
        "{} ({})\nenv: {}\nstatus: {:?} (desired: {:?})\nhost_alias: {}\nimage_drift: {}\nstop_at: {}\nhard_end: {}",
        ws.name,
        ws.id,
        ws.env_id,
        ws.status,
        ws.desired_state,
        ws.host_alias,
        ws.image_drift,
        stop,
        hard
    )
}

#[derive(Debug, Serialize)]
struct OpenOutput {
    workspace: WorkspaceView,
    host_alias: String,
    ssh_config_path: String,
    known_hosts_path: String,
    cert_path: String,
    ssh_command: String,
    editor: String,
    launched: bool,
}

async fn cmd_open(ctx: &Ctx<'_>, args: OpenArgs) -> CliResult<ExitCode> {
    let client = ctx.client;
    if ctx.dry_run {
        let plan = json!({
            "dry_run": true,
            "action": "open",
            "target": args.name_or_id,
            "editor": format!("{:?}", args.editor).to_ascii_lowercase(),
            "no_launch": args.no_launch,
        });
        return ctx.show(&plan, |_| {
            format!(
                "dry-run: would ensure workspace `{}` is running, configure SSH, and open ({:?})",
                args.name_or_id, args.editor
            )
        });
    }

    let mut ws = client.ws_show(&args.name_or_id).await?;
    if ws.status != WorkspaceRuntimeStatus::Running
        || ws.desired_state != WorkspaceDesiredState::Running
    {
        let wake = ops::ws_up(ws.env_id, ws.name, ws.repo_url)?;
        ws = wake.send(client).await?.workspace;
        if ws.status != WorkspaceRuntimeStatus::Running {
            ws = wait_for_running(client, &ws.id, client.timeout()).await?;
        }
    }

    let exe_path = current_exe()?;
    let prep = prepare_ssh(client, ctx.state_dir, &ws, &exe_path, None).await?;
    if !args.no_ssh_include {
        let user_path = std::env::var_os("AGENT_DEVBOX_USER_SSH_CONFIG")
            .map(std::path::PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".ssh/config")))
            .ok_or_else(|| {
                CliError::new(ErrorCode::SetupRequired, "cannot locate user SSH config")
            })?;
        crate::ssh::ensure_user_ssh_include(&user_path, &prep.ssh_config_path)?;
    }
    let ssh_command = format_ssh_command(&prep.ssh_config_path, &prep.host_alias);

    let launched = if args.no_launch {
        false
    } else {
        match args.editor {
            EditorChoice::Cursor | EditorChoice::Code => {
                launch_editor(args.editor, &prep.host_alias)?;
                true
            }
            EditorChoice::Ssh | EditorChoice::None => false,
        }
    };

    let out = OpenOutput {
        workspace: ws,
        host_alias: prep.host_alias,
        ssh_config_path: prep.ssh_config_path.to_string_lossy().to_string(),
        known_hosts_path: prep.known_hosts_path.to_string_lossy().to_string(),
        cert_path: prep.cert_path.to_string_lossy().to_string(),
        ssh_command,
        editor: format!("{:?}", args.editor).to_ascii_lowercase(),
        launched,
    };

    ctx.show(&out, |o| {
        if o.launched {
            format!(
                "opened {} ({}) via {}\nssh_config: {}\nssh_command: {}",
                o.workspace.name, o.host_alias, o.editor, o.ssh_config_path, o.ssh_command
            )
        } else {
            format!(
                "ready {} ({})\nssh_config: {}\nssh_command: {}",
                o.workspace.name, o.host_alias, o.ssh_config_path, o.ssh_command
            )
        }
    })
}

async fn cmd_ssh_cert(client: &ApiClient, state_dir: &Path, host_alias: &str) -> CliResult<()> {
    let ws_id = parse_host_alias(host_alias)?;
    if is_cached_cert_fresh(state_dir, host_alias, CERT_MIN_REMAINING_SECS) {
        return Ok(());
    }
    let pub_key = ensure_keypair(state_dir)?;
    // Inherited from the app session's SSH child through Match exec.
    let editor_session = editor_session_from_env()?;
    let cert_resp = client
        .request_ssh_cert(ws_id, &pub_key, editor_session.as_deref())
        .await?;
    write_cert_atomic(state_dir, host_alias, &cert_resp.certificate)?;
    Ok(())
}

#[test]
fn plain_output_is_bounded() {
    let bounded = bound_plain("x".repeat(MAX_STDOUT_BYTES * 2));
    assert!(bounded.len() <= MAX_STDOUT_BYTES);
    assert!(bounded.ends_with("use --json for the full result"));
}
