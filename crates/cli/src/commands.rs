use std::path::Path;

use agent_devbox_protocol::{
    is_valid_workspace_name, Envelope, ErrorCode, ExitCode, WorkspaceDesiredState,
    WorkspaceRuntimeStatus, WorkspaceUpRequest, WorkspaceView,
};
use serde::Serialize;
use serde_json::json;

use crate::args::{Cli, Command, EditorChoice, EnvCommand, OpenArgs, WsCommand, WsUpArgs};
use crate::client::{editor_session_from_env, ApiClient};
use crate::config::{parse_env_id, parse_host_alias, resolve_state_dir, AuthMode};
use crate::doctor::{run_doctor, CheckStatus, DoctorReport};
use crate::error::{CliError, CliResult};
use crate::output::{emit_json, write_stderr_line, write_stdout_line};
use crate::proxy::run_ssh_proxy;
use crate::ssh::{
    ensure_keypair, format_ssh_command, is_cached_cert_fresh, launch_editor, write_cert_atomic,
    CERT_MIN_REMAINING_SECS,
};
use crate::workspace::{current_exe, prepare_ssh, wait_for_running};

/// Executes the parsed CLI command and returns the exact process `ExitCode`.
pub async fn dispatch(cli: Cli) -> ExitCode {
    let state_dir = match resolve_state_dir() {
        Ok(dir) => dir,
        Err(err) => return report_error(cli.json, None, &[], err),
    };

    let auth = AuthMode::from_env();
    let client = match ApiClient::new(&cli.url, cli.timeout, auth) {
        Ok(c) => c,
        Err(err) => return report_error(cli.json, Some(&state_dir), &[], err),
    };
    let secrets = client.secret_values();

    // Hidden internal commands have strict stdout contracts (silent / raw SSH bytes only).
    match &cli.command {
        Command::SshCert { host_alias } => {
            return match cmd_ssh_cert(&client, &state_dir, host_alias).await {
                Ok(()) => ExitCode::Ok,
                Err(err) => {
                    write_stderr_line(&format_plain_error(&err));
                    err.exit_code()
                }
            };
        }
        Command::SshProxy { host_alias } => {
            return match run_ssh_proxy(&client, host_alias).await {
                Ok(()) => ExitCode::Ok,
                Err(err) => {
                    write_stderr_line(&format_plain_error(&err));
                    err.exit_code()
                }
            };
        }
        Command::Mcp => {
            // Stdout carries protocol messages only; every diagnostic goes to stderr.
            return crate::mcp::run_stdio(client, state_dir).await;
        }
        _ => {}
    }

    let ctx = crate::apps::Ctx {
        client: &client,
        state_dir: &state_dir,
        json: cli.json,
        dry_run: cli.dry_run,
        secrets: &secrets,
    };
    let result = match cli.command {
        Command::Doctor => cmd_doctor(&client, &state_dir, cli.json, &secrets).await,
        Command::Whoami => cmd_whoami(&client, &state_dir, cli.json, &secrets).await,
        Command::Env { command } => match command {
            EnvCommand::List => cmd_env_list(&client, &state_dir, cli.json, &secrets).await,
            EnvCommand::Show { id } => {
                cmd_env_show(&client, &state_dir, cli.json, &secrets, &id).await
            }
            EnvCommand::Check { id } => {
                cmd_env_check(&client, &state_dir, cli.json, &secrets, &id).await
            }
        },
        Command::Ws { command } => match command {
            WsCommand::Up(args) => {
                cmd_ws_up(&client, &state_dir, cli.json, cli.dry_run, &secrets, args).await
            }
            WsCommand::List => cmd_ws_list(&client, &state_dir, cli.json, &secrets).await,
            WsCommand::Show { name_or_id } => {
                cmd_ws_show(&client, &state_dir, cli.json, &secrets, &name_or_id).await
            }
            WsCommand::Extend {
                name_or_id,
                minutes,
            } => {
                cmd_ws_extend(
                    &client,
                    &state_dir,
                    cli.json,
                    cli.dry_run,
                    &secrets,
                    &name_or_id,
                    minutes,
                )
                .await
            }
            WsCommand::Upgrade { name_or_id } => {
                cmd_ws_upgrade(
                    &client,
                    &state_dir,
                    cli.json,
                    cli.dry_run,
                    &secrets,
                    &name_or_id,
                )
                .await
            }
            WsCommand::Stop { name_or_id } => {
                cmd_ws_stop(
                    &client,
                    &state_dir,
                    cli.json,
                    cli.dry_run,
                    &secrets,
                    &name_or_id,
                )
                .await
            }
            WsCommand::Rm { name_or_id, yes } => {
                cmd_ws_rm(
                    &client,
                    &state_dir,
                    cli.json,
                    cli.dry_run,
                    &secrets,
                    &name_or_id,
                    yes,
                )
                .await
            }
        },
        Command::Open(args) => {
            cmd_open(&client, &state_dir, cli.json, cli.dry_run, &secrets, args).await
        }
        Command::App { command } => crate::apps::cmd_app(&ctx, command).await,
        Command::Deploy { command } => crate::apps::cmd_deploy(&ctx, command).await,
        Command::Release { command } => crate::apps::cmd_release(&ctx, command).await,
        Command::Access { command } => crate::apps::cmd_access(&ctx, command).await,
        Command::Confirm { command } => crate::apps::cmd_confirm(&ctx, command).await,
        Command::Admin { command } => crate::apps::cmd_admin(&ctx, command).await,
        Command::SshCert { .. } | Command::SshProxy { .. } | Command::Mcp => unreachable!(),
    };

    match result {
        Ok(code) => code,
        Err(err) => report_error(cli.json, Some(&state_dir), &secrets, err),
    }
}

pub(crate) fn emit_ok<T: Serialize>(
    json_mode: bool,
    state_dir: &Path,
    secrets: &[&str],
    data: &T,
    human: impl FnOnce(&T) -> String,
) -> CliResult<()> {
    if json_mode {
        emit_json(&Envelope::ok(data), state_dir, secrets)
    } else {
        write_stdout_line(&human(data))
    }
}

fn report_error(
    json_mode: bool,
    state_dir: Option<&Path>,
    secrets: &[&str],
    err: CliError,
) -> ExitCode {
    let code = err.exit_code();
    if json_mode {
        if let Some(dir) = state_dir {
            let env: Envelope<serde_json::Value> = err.into_envelope();
            if let Err(io_err) = emit_json(&env, dir, secrets) {
                write_stderr_line(&format_plain_error(&io_err));
            }
        } else {
            let env: Envelope<serde_json::Value> = err.into_envelope();
            if let Ok(s) = serde_json::to_string_pretty(&env) {
                let _ = write_stdout_line(&s);
            }
        }
    } else {
        write_stderr_line(&format_plain_error(&err));
    }
    code
}

fn format_plain_error(err: &CliError) -> String {
    let reason = err
        .details
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(|r| r.as_str());
    let head = match reason {
        Some(reason) => format!("error ({reason}): {}", err.message),
        None => format!("error: {}", err.message),
    };
    let mut text = match &err.hint {
        Some(hint) => format!("{head}\nhint: {hint}"),
        None => head,
    };
    if let Some(next) = err
        .details
        .as_ref()
        .and_then(|d| d.get("next_action"))
        .and_then(|n| n.as_str())
    {
        text.push_str(&format!("\nnext: {next}"));
    }
    text
}

async fn cmd_doctor(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    secrets: &[&str],
) -> CliResult<ExitCode> {
    let report = run_doctor(client, state_dir).await;
    emit_ok(json_mode, state_dir, secrets, &report, format_doctor)?;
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

async fn cmd_whoami(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    secrets: &[&str],
) -> CliResult<ExitCode> {
    let me = client.whoami().await?;
    emit_ok(json_mode, state_dir, secrets, &me, |m| {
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
    })?;
    Ok(ExitCode::Ok)
}

async fn cmd_env_list(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    secrets: &[&str],
) -> CliResult<ExitCode> {
    let list = client.env_list().await?;
    emit_ok(json_mode, state_dir, secrets, &list, |l| {
        if l.envs.is_empty() {
            return "no environments available".to_string();
        }
        l.envs
            .iter()
            .map(|e| format!("{}  {} ({:?})", e.id, e.name, e.data_tier))
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    Ok(ExitCode::Ok)
}

async fn cmd_env_show(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    secrets: &[&str],
    id: &str,
) -> CliResult<ExitCode> {
    let resp = client.env_show(id).await?;
    emit_ok(json_mode, state_dir, secrets, &resp, |r| {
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
    })?;
    Ok(ExitCode::Ok)
}

async fn cmd_env_check(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    secrets: &[&str],
    id: &str,
) -> CliResult<ExitCode> {
    let resp = client.env_check(id).await?;
    emit_ok(json_mode, state_dir, secrets, &resp, |r| {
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

async fn cmd_ws_up(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    dry_run: bool,
    secrets: &[&str],
    args: WsUpArgs,
) -> CliResult<ExitCode> {
    parse_env_id(&args.env)?;
    if !is_valid_workspace_name(&args.name) {
        return Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("invalid workspace name `{}`", args.name),
            "Use 1-32 lowercase alphanumeric characters or hyphens (not starting/ending with `-`).",
        ));
    }

    let wait = args.should_wait();
    let req = WorkspaceUpRequest {
        env_id: args.env,
        name: args.name,
        repo_url: args.repo_url,
    };

    if dry_run {
        let plan = json!({
            "dry_run": true,
            "action": "ws_up",
            "method": "POST",
            "path": "/api/v1/workspaces",
            "body": req,
            "wait": wait,
        });
        emit_ok(json_mode, state_dir, secrets, &plan, |p| {
            format!(
                "dry-run: would POST /api/v1/workspaces env={} name={} wait={}",
                p["body"]["env_id"].as_str().unwrap_or(""),
                p["body"]["name"].as_str().unwrap_or(""),
                wait
            )
        })?;
        return Ok(ExitCode::Ok);
    }

    let mut up_resp = client.ws_up(&req).await?;
    if wait && up_resp.workspace.status != WorkspaceRuntimeStatus::Running {
        up_resp.workspace =
            wait_for_running(client, &up_resp.workspace.id, client.timeout()).await?;
    }

    emit_ok(json_mode, state_dir, secrets, &up_resp, |r| {
        format!(
            "{} ({}) env={} status={:?} created={}",
            r.workspace.name, r.workspace.id, r.workspace.env_id, r.workspace.status, r.created
        )
    })?;
    Ok(ExitCode::Ok)
}

async fn cmd_ws_list(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    secrets: &[&str],
) -> CliResult<ExitCode> {
    let resp = client.ws_list().await?;
    emit_ok(json_mode, state_dir, secrets, &resp, |r| {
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
    })?;
    Ok(ExitCode::Ok)
}

async fn cmd_ws_show(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    secrets: &[&str],
    name_or_id: &str,
) -> CliResult<ExitCode> {
    let ws = client.ws_show(name_or_id).await?;
    emit_ok(json_mode, state_dir, secrets, &ws, format_workspace)?;
    Ok(ExitCode::Ok)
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

async fn cmd_ws_extend(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    dry_run: bool,
    secrets: &[&str],
    name_or_id: &str,
    minutes: Option<u32>,
) -> CliResult<ExitCode> {
    if dry_run {
        let plan = json!({
            "dry_run": true,
            "action": "ws_extend",
            "method": "POST",
            "path": format!("/api/v1/workspaces/{name_or_id}/extend"),
            "body": { "minutes": minutes },
        });
        emit_ok(json_mode, state_dir, secrets, &plan, |_| {
            format!(
                "dry-run: would POST /api/v1/workspaces/{name_or_id}/extend minutes={minutes:?}"
            )
        })?;
        return Ok(ExitCode::Ok);
    }

    let ws = client.ws_extend(name_or_id, minutes).await?;
    emit_ok(json_mode, state_dir, secrets, &ws, format_workspace)?;
    Ok(ExitCode::Ok)
}

async fn cmd_ws_upgrade(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    dry_run: bool,
    secrets: &[&str],
    name_or_id: &str,
) -> CliResult<ExitCode> {
    if dry_run {
        let path = format!("/api/v1/workspaces/{name_or_id}/upgrade");
        let plan = json!({"dry_run":true,"action":"ws_upgrade","method":"POST","path":path});
        emit_ok(json_mode, state_dir, secrets, &plan, |_| {
            format!("dry-run: would POST {path}")
        })?;
    } else {
        let result = client.ws_upgrade(name_or_id).await?;
        // Match exec must not reuse a still-fresh certificate from the old generation.
        let alias = &result.workspace.host_alias;
        crate::config::parse_host_alias(alias)?;
        let path = crate::config::ssh_cert_path(state_dir, alias);
        if let Err(err) = std::fs::remove_file(path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(CliError::with_hint(
                    ErrorCode::SetupRequired,
                    format!("upgraded but could not clear the old certificate: {err}"),
                    format!("Run: agent-devbox open {name_or_id}"),
                ));
            }
        }
        emit_ok(json_mode, state_dir, secrets, &result, |r| {
            format_workspace(&r.workspace)
        })?;
    }
    Ok(ExitCode::Ok)
}
async fn cmd_ws_stop(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    dry_run: bool,
    secrets: &[&str],
    name_or_id: &str,
) -> CliResult<ExitCode> {
    if dry_run {
        let plan = json!({
            "dry_run": true,
            "action": "ws_stop",
            "method": "POST",
            "path": format!("/api/v1/workspaces/{name_or_id}/stop"),
        });
        emit_ok(json_mode, state_dir, secrets, &plan, |_| {
            format!("dry-run: would POST /api/v1/workspaces/{name_or_id}/stop")
        })?;
        return Ok(ExitCode::Ok);
    }

    let ws = client.ws_stop(name_or_id).await?;
    emit_ok(json_mode, state_dir, secrets, &ws, format_workspace)?;
    Ok(ExitCode::Ok)
}

async fn cmd_ws_rm(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    dry_run: bool,
    secrets: &[&str],
    name_or_id: &str,
    yes: bool,
) -> CliResult<ExitCode> {
    if !yes {
        return Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("refusing to delete workspace `{name_or_id}` without --yes"),
            format!("Re-run with: agent-devbox ws rm {name_or_id} --yes"),
        ));
    }

    if dry_run {
        let plan = json!({
            "dry_run": true,
            "action": "ws_rm",
            "method": "DELETE",
            "path": format!("/api/v1/workspaces/{name_or_id}"),
        });
        emit_ok(json_mode, state_dir, secrets, &plan, |_| {
            format!("dry-run: would DELETE /api/v1/workspaces/{name_or_id}")
        })?;
        return Ok(ExitCode::Ok);
    }

    let resp = client.ws_rm(name_or_id).await?;
    emit_ok(json_mode, state_dir, secrets, &resp, |r| {
        format!("deleted {} ({})", r.name, r.id)
    })?;
    Ok(ExitCode::Ok)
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

async fn cmd_open(
    client: &ApiClient,
    state_dir: &Path,
    json_mode: bool,
    dry_run: bool,
    secrets: &[&str],
    args: OpenArgs,
) -> CliResult<ExitCode> {
    if dry_run {
        let plan = json!({
            "dry_run": true,
            "action": "open",
            "target": args.name_or_id,
            "editor": format!("{:?}", args.editor).to_ascii_lowercase(),
            "no_launch": args.no_launch,
        });
        emit_ok(json_mode, state_dir, secrets, &plan, |_| {
            format!(
                "dry-run: would ensure workspace `{}` is running, configure SSH, and open ({:?})",
                args.name_or_id, args.editor
            )
        })?;
        return Ok(ExitCode::Ok);
    }

    let mut ws = client.ws_show(&args.name_or_id).await?;
    if ws.status != WorkspaceRuntimeStatus::Running
        || ws.desired_state != WorkspaceDesiredState::Running
    {
        let wake_req = WorkspaceUpRequest {
            env_id: ws.env_id.clone(),
            name: ws.name.clone(),
            repo_url: ws.repo_url.clone(),
        };
        let up = client.ws_up(&wake_req).await?;
        ws = up.workspace;
        if ws.status != WorkspaceRuntimeStatus::Running {
            ws = wait_for_running(client, &ws.id, client.timeout()).await?;
        }
    }

    let exe_path = current_exe()?;
    let prep = prepare_ssh(client, state_dir, &ws, &exe_path, None).await?;
    let host_alias = prep.host_alias;
    let cert_path = prep.cert_path;
    let known_hosts_path = prep.known_hosts_path;
    let ssh_config_path = prep.ssh_config_path;
    if !args.no_ssh_include {
        let user_path = std::env::var_os("AGENT_DEVBOX_USER_SSH_CONFIG")
            .map(std::path::PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".ssh/config")))
            .ok_or_else(|| {
                CliError::new(ErrorCode::SetupRequired, "cannot locate user SSH config")
            })?;
        crate::ssh::ensure_user_ssh_include(&user_path, &ssh_config_path)?;
    }
    let ssh_command = format_ssh_command(&ssh_config_path, &host_alias);

    let launched = if args.no_launch {
        false
    } else {
        match args.editor {
            EditorChoice::Cursor | EditorChoice::Code => {
                launch_editor(args.editor, &host_alias)?;
                true
            }
            EditorChoice::Ssh | EditorChoice::None => false,
        }
    };

    let out = OpenOutput {
        workspace: ws,
        host_alias,
        ssh_config_path: ssh_config_path.to_string_lossy().to_string(),
        known_hosts_path: known_hosts_path.to_string_lossy().to_string(),
        cert_path: cert_path.to_string_lossy().to_string(),
        ssh_command,
        editor: format!("{:?}", args.editor).to_ascii_lowercase(),
        launched,
    };

    emit_ok(json_mode, state_dir, secrets, &out, |o| {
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
    })?;

    Ok(ExitCode::Ok)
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
