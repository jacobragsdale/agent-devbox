//! Command dispatch and output.

use std::path::Path;

use agent_devbox_protocol::{Envelope, ExitCode, MAX_STDOUT_BYTES};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::args::{Cli, Command, EnvCommand};
use crate::builder;
use crate::client::ApiClient;
use crate::config::{resolve_state_dir, AuthMode};
use crate::doctor::{run_doctor, CheckStatus, DoctorReport};
use crate::error::{CliError, CliResult};
use crate::explain::explain;
use crate::ops::Change;
use crate::output::{emit_json, write_stderr_line, write_stdout_line};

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
        Command::List { words } => builder::list(&ctx, &words).await,
        Command::Create {
            name,
            purpose,
            env,
            folder,
        } => {
            let req = builder::Create {
                name,
                purpose,
                env,
                folder,
            };
            builder::create(&ctx, req).await
        }
        Command::Pull { app, folder } => builder::pull(&ctx, &app, folder).await,
        Command::Push { message } => builder::push(&ctx, message).await,
        Command::Status { app } => builder::status(&ctx, &app).await,
        Command::Share {
            people,
            app,
            review,
        } => {
            let req = builder::Share {
                people,
                app: app.into(),
                review,
            };
            builder::share(&ctx, req).await
        }
        Command::Unshare { people, app } => builder::unshare(&ctx, people, &app.into()).await,
        Command::Viewers { app } => builder::viewers(&ctx, &app).await,
        Command::Publish { app } => builder::publish(&ctx, &app).await,
        Command::Rollback { app, to } => builder::rollback(&ctx, &app, to).await,
        Command::History { app } => builder::history(&ctx, &app).await,
        Command::Restore { version, app } => builder::restore(&ctx, version, &app.into()).await,
        Command::Doctor => cmd_doctor(&ctx).await,
        Command::Whoami => cmd_whoami(&ctx).await,
        Command::Env { command } => cmd_env(&ctx, command).await,
        Command::App { command } => crate::apps::cmd_app(&ctx, command).await,
        Command::Deploy { command } => crate::apps::cmd_deploy(&ctx, command).await,
        Command::Release { command } => crate::apps::cmd_release(&ctx, command).await,
        Command::Access { command } => crate::apps::cmd_access(&ctx, command).await,
        Command::Confirm { command } => crate::apps::cmd_confirm(&ctx, command).await,
        Command::Admin { command } => crate::apps::cmd_admin(&ctx, command).await,
    };
    match result {
        Ok(code) => code,
        Err(err) => report_error(cli.json, Some(&state_dir), explain(err)),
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
            "{} ({})\nprincipal_id: {}\ngroups: {}",
            m.display_name,
            m.upn,
            m.principal_id,
            if groups.is_empty() { "none" } else { &groups },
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
                .map(|e| format!("{}  {}: {}", e.id, e.name, e.description))
                .collect::<Vec<_>>()
                .join("\n")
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

#[test]
fn plain_output_is_bounded() {
    let bounded = bound_plain("x".repeat(MAX_STDOUT_BYTES * 2));
    assert!(bounded.len() <= MAX_STDOUT_BYTES);
    assert!(bounded.ends_with("use --json for the full result"));
}
