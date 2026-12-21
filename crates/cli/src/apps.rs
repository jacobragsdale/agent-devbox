//! CLI verbs for managed apps: `app`, `deploy`, `release`, `access`, `confirm`, `admin`.
//!
//! Nothing here can confirm a release, rollback or grant. Those return the page where the
//! owner (and, for a new audience, an approver) confirms in a browser.

use std::path::Path;
use std::time::Duration;

use agent_devbox_protocol::{
    app_routes, is_valid_slug, reasons, AccessChangeRequest, AccessChangeResponse, AccessScope,
    AdminPauseRequest, AppCreateRequest, AppOpenRequest, AppRestoreRequest, ConfirmationRequired,
    ConfirmationView, EditorSessionHolder, Envelope, ErrorCode, ExitCode, HeldAction,
    HeldReleaseRequest, PodStopRequest, PreviewAction, RejectedFile, ReleaseCreateRequest,
    ReleasePromoteRequest, ReleaseView, RollbackRequest, SaveResponse, SaveStatus, ToolError,
    ToolOp, ToolResult, WorkspaceDesiredState, MAX_STDOUT_BYTES,
};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::args::{
    AccessCommand, AdminCommand, AppCommand, ConfirmCommand, DeployCommand, HeldActionArg,
    ReleaseCommand,
};
use crate::client::{fill, ApiClient};
use crate::commands::emit_ok;
use crate::config::parse_env_id;
use crate::error::{CliError, CliResult};
use crate::explain::{exit_code_for, explain_cli};
use crate::ids::{request_id_or_new, validate_app_ref, validate_commit, validate_workspace_id};
use crate::output::emit_json;
use crate::session::{session_reasons as sr, ssh_program, WorkspaceSession};
use crate::workspace::{
    cli_reason, current_exe, load_cli_session, open_app, start_session, store_cli_session,
    OpenedApp, APP_START_WAIT,
};

pub struct Ctx<'a> {
    pub client: &'a ApiClient,
    pub state_dir: &'a Path,
    pub json: bool,
    pub dry_run: bool,
    pub secrets: &'a [&'a str],
}

impl Ctx<'_> {
    fn emit<T: Serialize>(&self, data: &T, human: impl FnOnce(&T) -> String) -> CliResult<()> {
        emit_ok(self.json, self.state_dir, self.secrets, data, |d| {
            bound_plain(human(d))
        })
    }

    /// Like `emit`, also redacting `extra` (a writer session ID) from the output.
    fn emit_redacting<T: Serialize>(
        &self,
        data: &T,
        extra: &str,
        human: impl FnOnce(&T) -> String,
    ) -> CliResult<()> {
        let mut secrets = self.secrets.to_vec();
        secrets.push(extra);
        if self.json {
            emit_json(&Envelope::ok(data), self.state_dir, &secrets)
        } else {
            let text = agent_devbox_protocol::redact_text(&human(data), &secrets);
            crate::output::write_stdout_line(&bound_plain(text))
        }
    }

    fn plan(&self, action: &str, method: &str, path: &str, body: Value) -> CliResult<ExitCode> {
        let plan = json!({
            "dry_run": true,
            "action": action,
            "method": method,
            "path": path,
            "body": body,
        });
        self.emit(&plan, |_| format!("dry-run: would {method} {path}"))?;
        Ok(ExitCode::Ok)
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

/// Adds the idempotency key to a result so a caller can retry with it.
fn with_request_id<T: Serialize>(request_id: &str, data: &T) -> Value {
    match serde_json::to_value(data) {
        Ok(Value::Object(mut map)) => {
            map.insert("request_id".into(), Value::String(request_id.into()));
            Value::Object(map)
        }
        Ok(other) => json!({ "request_id": request_id, "result": other }),
        Err(_) => json!({ "request_id": request_id }),
    }
}

/// The serde (wire) spelling of an enum value, such as `saved_partial`.
fn wire<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn path_for(template: &str, app: &str) -> String {
    fill(template, &[("app", app)])
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

fn non_empty(field: &str, value: &str) -> CliResult<()> {
    if value.trim().is_empty() {
        Err(CliError::new(
            ErrorCode::InvalidInput,
            format!("--{field} must not be empty"),
        ))
    } else {
        Ok(())
    }
}

/// Maps a workspace tool error onto the CLI's error codes, keeping `reason` in details.
pub fn tool_to_cli(err: ToolError) -> CliError {
    let code = exit_code_for(&err.reason).unwrap_or(match err.reason.as_str() {
        sr::TIMEOUT => ErrorCode::Timeout,
        "invalid_input" => ErrorCode::InvalidInput,
        "not_found" => ErrorCode::NotFound,
        _ => ErrorCode::RuntimeError,
    });
    CliError {
        code,
        message: err.message,
        hint: err.hint,
        details: Some(json!({ "reason": err.reason })),
    }
}

fn confirmation_lines(c: &ConfirmationRequired) -> Vec<String> {
    let mut lines = vec![
        format!(
            "Confirm in a browser ({}): {}",
            wire(&c.confirmation.required_role),
            c.confirmation.url
        ),
        format!(
            "  {} (expires {})",
            c.confirmation.summary,
            c.confirmation.expires_at.to_rfc3339()
        ),
    ];
    for also in &c.also_required {
        lines.push(format!(
            "Also required, by the {}: {}",
            wire(&also.required_role),
            also.url
        ));
        lines.push(format!("  {}", also.summary));
    }
    lines
}

fn with_next(mut v: Value, next: String) -> Value {
    if let Value::Object(map) = &mut v {
        map.insert("next_action".into(), Value::String(next));
    }
    v
}

// ---------------------------------------------------------------------------------------
// app
// ---------------------------------------------------------------------------------------

// Every verb's errors go through `explain_cli`, so a reason exits and reads the same
// whether the API or the workspace helper sent it.

pub async fn cmd_app(ctx: &Ctx<'_>, command: AppCommand) -> CliResult<ExitCode> {
    let app = match &command {
        AppCommand::Create { .. } | AppCommand::List { .. } => None,
        AppCommand::Status { app }
        | AppCommand::Open { app, .. }
        | AppCommand::Save { app, .. }
        | AppCommand::Check { app }
        | AppCommand::Preview { app, .. }
        | AppCommand::History { app, .. }
        | AppCommand::Restore { app, .. }
        | AppCommand::Stop { app, .. }
        | AppCommand::Sync { app, .. } => Some(app.clone()),
    };
    app_verb(ctx, command)
        .await
        .map_err(|e| explain_cli(e, app.as_deref()))
}

async fn app_verb(ctx: &Ctx<'_>, command: AppCommand) -> CliResult<ExitCode> {
    match command {
        AppCommand::Create {
            name,
            purpose,
            env,
            slug,
            template,
            request_id,
        } => app_create(ctx, name, purpose, env, slug, template, request_id).await,
        AppCommand::List { query } => {
            let list = ctx.client.app_list(query.as_deref()).await?;
            ctx.emit(&list, |l| {
                if l.apps.is_empty() {
                    return "no apps yet\nnext: agent-devbox app create --name <name> --purpose <purpose> --env <sbu/name>".into();
                }
                let mut lines = Vec::new();
                for a in &l.apps {
                    let live = a
                        .live_release
                        .map(|n| format!("live r{n}"))
                        .unwrap_or_else(|| "not live".into());
                    lines.push(format!(
                        "{}  {}  {}  {}  {live}",
                        a.id,
                        a.slug,
                        a.name,
                        wire(&a.state)
                    ));
                }
                lines.push("next: agent-devbox app status <slug>".into());
                lines.join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
        AppCommand::Status { app } => {
            let status = ctx.client.app_status(&app).await?;
            ctx.emit(&status, |s| {
                let mut lines = vec![
                    format!("{} ({}, slug {})", s.app.name, s.app.id, s.app.slug),
                    s.summary.clone(),
                    format!(
                        "draft: {} saved {}{}",
                        short(&s.draft.commit),
                        s.draft.saved_at.to_rfc3339(),
                        if s.draft.ahead_of_latest_release {
                            " (not yet in a release)"
                        } else {
                            ""
                        }
                    ),
                ];
                if let Some(ws) = &s.workspace {
                    lines.push(format!("workspace: {}", wire(&ws.status)));
                }
                if let Some(disk) = s.disk_state {
                    lines.push(format!("disk: {}", wire(&disk)));
                }
                for held in &s.held {
                    lines.push(format!(
                        "held disk {} until {}: {}",
                        held.workspace_id,
                        held.held_until.to_rfc3339(),
                        held.reason
                    ));
                }
                if let Some(live) = &s.live {
                    lines.push(format!(
                        "production: release {}{}",
                        live.number,
                        live.prod
                            .url
                            .as_deref()
                            .map(|u| format!(" at {u}"))
                            .unwrap_or_default()
                    ));
                }
                for c in &s.pending_confirmations {
                    lines.push(format!(
                        "waiting for confirmation: {} ({})",
                        c.summary, c.url
                    ));
                }
                lines.push(format!("next: {}", s.next_action));
                lines.join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
        AppCommand::Open { app, take_over } => app_open(ctx, &app, take_over).await,
        AppCommand::Save {
            app,
            message,
            request_id,
        } => app_save(ctx, &app, message, request_id).await,
        AppCommand::Check { app } => app_check(ctx, &app).await,
        AppCommand::Preview { app, stop, forward } => app_preview(ctx, &app, stop, forward).await,
        AppCommand::History { app, limit } => {
            let history = ctx.client.app_history(&app, limit).await?;
            ctx.emit(&history, |h| {
                if h.checkpoints.is_empty() {
                    return "no checkpoints".into();
                }
                let mut lines: Vec<String> = h
                    .checkpoints
                    .iter()
                    .map(|c| {
                        let releases = if c.releases.is_empty() {
                            String::new()
                        } else {
                            format!(
                                "  [release {}]",
                                c.releases
                                    .iter()
                                    .map(u32::to_string)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        };
                        format!(
                            "{}  {}  {}  {}{releases}",
                            short(&c.commit),
                            c.saved_at.to_rfc3339(),
                            c.author_upn,
                            c.message
                        )
                    })
                    .collect();
                lines.push(format!(
                    "next: agent-devbox app restore {app} <commit>  or  agent-devbox deploy dev {app} --commit <commit>"
                ));
                lines.join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
        AppCommand::Restore {
            app,
            commit,
            request_id,
        } => {
            validate_app_ref(&app)?;
            validate_commit(&commit)?;
            let req = AppRestoreRequest {
                request_id: request_id_or_new(request_id)?,
                commit,
            };
            if ctx.dry_run {
                return ctx.plan(
                    "app_restore",
                    "POST",
                    &path_for(app_routes::APP_RESTORE, &app),
                    json!(req),
                );
            }
            let resp = ctx.client.app_restore(&app, &req).await?;
            let out = with_request_id(&req.request_id, &resp);
            ctx.emit(&out, |_| {
                let mut text = format!(
                    "draft restored from {}; new draft {}",
                    short(&resp.restored_from),
                    short(&resp.draft.commit)
                );
                if resp.workspace_sync_required {
                    text.push_str("\nnext: the open workspace still has the old files; ask your agent to run `sync`");
                } else {
                    text.push_str(&format!("\nnext: agent-devbox app open {app}"));
                }
                text
            })?;
            Ok(ExitCode::Ok)
        }
        AppCommand::Stop { app, message } => app_stop(ctx, &app, message).await,
        AppCommand::Sync { app, force } => app_sync(ctx, &app, force).await,
    }
}

async fn app_create(
    ctx: &Ctx<'_>,
    name: String,
    purpose: String,
    env: String,
    slug: Option<String>,
    template: Option<String>,
    request_id: Option<String>,
) -> CliResult<ExitCode> {
    non_empty("name", &name)?;
    non_empty("purpose", &purpose)?;
    parse_env_id(&env)?;
    if let Some(slug) = &slug {
        if !is_valid_slug(slug) {
            return Err(CliError::with_hint(
                ErrorCode::InvalidInput,
                format!("invalid slug `{slug}`"),
                "Use up to 48 lowercase letters, digits and `-`.",
            ));
        }
    }
    let req = AppCreateRequest {
        request_id: request_id_or_new(request_id)?,
        name,
        purpose,
        env_id: env,
        template,
        slug,
    };
    if ctx.dry_run {
        return ctx.plan("app_create", "POST", app_routes::APPS, json!(req));
    }
    let resp = ctx.client.app_create(&req).await?;
    let out = with_request_id(&req.request_id, &resp);
    ctx.emit(&out, |_| {
        format!(
            "{} {} ({}, slug {})\nnext: agent-devbox app open {}",
            if resp.created {
                "created"
            } else {
                "already exists:"
            },
            resp.app.name,
            resp.app.id,
            resp.app.slug,
            resp.app.slug
        )
    })?;
    Ok(ExitCode::Ok)
}

#[derive(Serialize)]
struct AppOpenOutput {
    app: agent_devbox_protocol::AppSummary,
    workspace: agent_devbox_protocol::WorkspaceView,
    /// Holder and expiry only: the session ID stays in the CLI's state directory.
    editor_session: EditorSessionHolder,
    workspace_created: bool,
    draft_commit: String,
    ssh_config_path: String,
    next_action: String,
}

async fn app_open(ctx: &Ctx<'_>, app: &str, take_over: bool) -> CliResult<ExitCode> {
    validate_app_ref(app)?;
    if ctx.dry_run {
        return ctx.plan(
            "app_open",
            "POST",
            &path_for(app_routes::APP_OPEN, app),
            json!({ "take_over": take_over, "session_id": load_cli_session(ctx.state_dir, app).map(|_| "[stored]") }),
        );
    }
    let exe = current_exe()?;
    let req = AppOpenRequest {
        session_id: load_cli_session(ctx.state_dir, app),
        take_over,
    };
    let opened = open_app(ctx.client, ctx.state_dir, &exe, app, &req, APP_START_WAIT)
        .await
        .map_err(|e| writer_hint(e, app))?;
    store_cli_session(
        ctx.state_dir,
        &opened.open.app.id,
        &opened.open.app.slug,
        &opened.open.editor_session.id,
    )?;
    let slug = opened.open.app.slug.clone();
    let session_id = opened.open.editor_session.id.clone();
    let out = AppOpenOutput {
        app: opened.open.app,
        workspace: opened.open.workspace,
        editor_session: EditorSessionHolder {
            holder_upn: opened.open.editor_session.holder_upn,
            expires_at: opened.open.editor_session.expires_at,
        },
        workspace_created: opened.open.workspace_created,
        draft_commit: opened.open.draft_commit,
        ssh_config_path: opened.prep.ssh_config_path.to_string_lossy().to_string(),
        next_action: format!(
            "Edit with your desktop agent (agent-devbox mcp), then run: agent-devbox app save {slug}"
        ),
    };
    ctx.emit_redacting(&out, &session_id, |o| {
        format!(
            "open {} ({}): workspace {}{}\nnext: {}",
            o.app.name,
            o.app.id,
            wire(&o.workspace.status),
            if o.workspace_created {
                ", new disk filled from the saved draft"
            } else {
                ""
            },
            o.next_action
        )
    })?;
    Ok(ExitCode::Ok)
}

fn writer_hint(err: CliError, app: &str) -> CliError {
    explain_cli(err, Some(app))
}

/// Opens the app with this terminal's writer session and connects to its tool server.
async fn cli_session(
    ctx: &Ctx<'_>,
    app: &str,
    idle: Option<Duration>,
) -> CliResult<(OpenedApp, WorkspaceSession)> {
    let exe = current_exe()?;
    let req = AppOpenRequest {
        session_id: load_cli_session(ctx.state_dir, app),
        take_over: false,
    };
    let opened = open_app(ctx.client, ctx.state_dir, &exe, app, &req, APP_START_WAIT)
        .await
        .map_err(|e| writer_hint(e, app))?;
    store_cli_session(
        ctx.state_dir,
        &opened.open.app.id,
        &opened.open.app.slug,
        &opened.open.editor_session.id,
    )?;
    let session = start_session(
        ctx.client,
        ctx.state_dir,
        &exe,
        &opened,
        ssh_program(),
        idle,
        true,
    );
    if let Err(err) = session.connect().await {
        session.close().await;
        return Err(tool_to_cli(err));
    }
    Ok((opened, session))
}

fn session_plan(ctx: &Ctx<'_>, action: &str, app: &str, op: &ToolOp) -> CliResult<ExitCode> {
    let plan = json!({
        "dry_run": true,
        "action": action,
        "method": "POST",
        "path": path_for(app_routes::APP_OPEN, app),
        "then": op,
    });
    ctx.emit(&plan, |_| {
        format!("dry-run: would open {app} and send `{action}` to its workspace")
    })?;
    Ok(ExitCode::Ok)
}

async fn app_save(
    ctx: &Ctx<'_>,
    app: &str,
    message: Option<String>,
    request_id: Option<String>,
) -> CliResult<ExitCode> {
    validate_app_ref(app)?;
    let request_id = request_id_or_new(request_id)?;
    let op = ToolOp::Save {
        request_id: request_id.clone(),
        message,
    };
    if ctx.dry_run {
        return session_plan(ctx, "save", app, &op);
    }
    let (_opened, session) = cli_session(ctx, app, None).await?;
    let result = session.request(op, None).await;
    session.close().await;
    match result.map_err(tool_to_cli)? {
        ToolResult::Saved(saved) => {
            let mut base = Map::new();
            base.insert("request_id".into(), json!(request_id));
            base.insert("next_action".into(), json!(save_next_action(&saved, app)));
            let out = save_summary(&saved, base, fits_stdout);
            ctx.emit(&out, format_save)?;
            Ok(ExitCode::Ok)
        }
        // No edits of its own, and the draft had moved on: the helper loaded it instead.
        ToolResult::Synced { commit, files } => {
            let next_action = format!("agent-devbox app status {app}");
            let out = json!({
                "request_id": request_id,
                "status": "synced",
                "commit": commit,
                "files": files,
                "next_action": next_action,
            });
            ctx.emit(&out, |_| {
                format!(
                    "nothing to save: {app} had no edits of its own and now holds saved draft {} ({files} files)\nnext: {next_action}",
                    short(&commit)
                )
            })?;
            Ok(ExitCode::Ok)
        }
        other => Err(unexpected("save", &other)),
    }
}

fn save_next_action(saved: &SaveResponse, app: &str) -> String {
    match saved.status {
        SaveStatus::SavedPartial => format!(
            "Fix or remove the refused files, then run `agent-devbox app save {app}` again. The rest is saved; `agent-devbox deploy dev {app}` builds it without them."
        ),
        SaveStatus::Saved | SaveStatus::Unchanged => format!("agent-devbox deploy dev {app}"),
    }
}

/// True when `data` fits the stdout bound as a pretty `--json` envelope, with room for
/// redaction to lengthen short secrets.
fn fits_stdout(data: &Value) -> bool {
    let envelope = json!({ "ok": true, "data": data });
    serde_json::to_string_pretty(&envelope).is_ok_and(|s| s.len() + 512 <= MAX_STDOUT_BYTES)
}

/// Characters of one refused file's detail kept in a save summary.
const REJECTED_DETAIL_CHARS: usize = 200;

pub(crate) fn shorten(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

/// `base` with `full` under `key` when that satisfies `fits`, else with `compact`, else with
/// the longest prefix of `compact` that fits plus `<key>_not_listed` and `cut_extra`.
/// `compact` must list the same items as `full`, each no larger.
pub(crate) fn fit_list(
    base: &Map<String, Value>,
    key: &str,
    full: Vec<Value>,
    compact: Vec<Value>,
    cut_extra: &[(&str, Value)],
    fits: impl Fn(&Value) -> bool,
) -> Value {
    let note = format!("{key}_note");
    let with = |items: &[Value], extra: &[(&str, Value)]| {
        let mut v = base.clone();
        v.insert(key.into(), Value::Array(items.to_vec()));
        for (k, val) in extra {
            v.insert((*k).into(), val.clone());
        }
        Value::Object(v)
    };
    let candidate = with(&full, &[]);
    if fits(&candidate) {
        return candidate;
    }
    let candidate = with(
        &compact,
        &[(
            note.as_str(),
            json!("Details were left out to fit the size limit."),
        )],
    );
    if fits(&candidate) {
        return candidate;
    }
    let not_listed = format!("{key}_not_listed");
    let partial = |n: usize| {
        let mut extra = vec![
            (not_listed.as_str(), json!(compact.len() - n)),
            (
                note.as_str(),
                json!(format!(
                    "Only the first {n} of {} fit the size limit.",
                    compact.len()
                )),
            ),
        ];
        extra.extend(cut_extra.iter().cloned());
        with(&compact[..n], &extra)
    };
    // The longest prefix that fits; a shorter one always fits when a longer one does.
    let (mut lo, mut hi) = (0, compact.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(&partial(mid)) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    partial(lo)
}

/// `RejectedFile.reason` of the helper's entry standing for files it did not list.
const HELPER_NOT_LISTED: &str = "not_listed";
/// The per-reason key counting files the workspace refused without listing them.
const UNLISTED_BY_WORKSPACE: &str = "unlisted_by_workspace";

/// N from the helper's `... and N more` marker.
fn helper_more(marker: &RejectedFile) -> Option<usize> {
    marker
        .path
        .strip_prefix("... and ")?
        .strip_suffix(" more")?
        .parse()
        .ok()
}

/// A save result that names each refused file with its reason while satisfying `fits`.
/// Details go first; if the list itself must be cut, a count per reason covers every file.
pub(crate) fn save_summary(
    saved: &SaveResponse,
    mut base: Map<String, Value>,
    fits: impl Fn(&Value) -> bool,
) -> Value {
    base.insert("status".into(), json!(saved.status));
    base.insert("commit".into(), json!(saved.commit));
    base.insert("parent".into(), json!(saved.parent));
    base.insert("saved_at".into(), json!(saved.saved_at));
    base.insert("tree_digest".into(), json!(saved.tree_digest));
    if saved.rejected.is_empty() {
        return Value::Object(base);
    }
    // The helper ends an over-long list with one marker entry instead of the rest.
    let (markers, listed): (Vec<&RejectedFile>, Vec<&RejectedFile>) = saved
        .rejected
        .iter()
        .partition(|r| r.reason == HELPER_NOT_LISTED);
    // An unreadable marker still stands for at least one file.
    let unlisted: usize = markers.iter().map(|m| helper_more(m).unwrap_or(1)).sum();
    base.insert("rejected_count".into(), json!(listed.len() + unlisted));
    if unlisted > 0 {
        base.insert("rejected_unlisted_by_workspace".into(), json!(unlisted));
    }
    let entry = |r: &RejectedFile, detail: bool| {
        let mut e = json!({ "path": r.path, "reason": r.reason });
        if let Some(line) = r.line {
            e["line"] = json!(line);
        }
        if detail {
            e["detail"] = json!(shorten(&r.detail, REJECTED_DETAIL_CHARS));
        }
        e
    };
    let mut by_reason: std::collections::BTreeMap<&str, usize> = Default::default();
    for r in &listed {
        *by_reason.entry(r.reason.as_str()).or_default() += 1;
    }
    if unlisted > 0 {
        by_reason.insert(UNLISTED_BY_WORKSPACE, unlisted);
    }
    fit_list(
        &base,
        "rejected",
        listed.iter().map(|r| entry(r, true)).collect(),
        listed.iter().map(|r| entry(r, false)).collect(),
        &[("rejected_by_reason", json!(by_reason))],
        fits,
    )
}

fn format_save(v: &Value) -> String {
    let status = v["status"].as_str().unwrap_or_default();
    let mut lines = vec![format!(
        "{}: draft {} (parent {})",
        match status {
            "saved_partial" => "saved except refused files",
            other => other,
        },
        short(v["commit"].as_str().unwrap_or_default()),
        short(v["parent"].as_str().unwrap_or_default())
    )];
    for r in v["rejected"].as_array().into_iter().flatten() {
        let line = r["line"]
            .as_u64()
            .map(|l| format!(":{l}"))
            .unwrap_or_default();
        let detail = r["detail"]
            .as_str()
            .map(|d| format!(": {d}"))
            .unwrap_or_default();
        lines.push(format!(
            "refused {}{line} ({}){detail}",
            r["path"].as_str().unwrap_or_default(),
            r["reason"].as_str().unwrap_or_default()
        ));
    }
    if let Some(n) = v["rejected_not_listed"].as_u64() {
        let counts = v["rejected_by_reason"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, c)| format!("{k} {c}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        lines.push(format!(
            "…and {n} more refused files (all refused files by reason: {counts})"
        ));
    }
    if let Some(n) = v["rejected_unlisted_by_workspace"].as_u64() {
        lines.push(format!(
            "…and {n} more refused files the workspace did not list; they still differ from the saved draft"
        ));
    }
    if let Some(next) = v["next_action"].as_str() {
        lines.push(format!("next: {next}"));
    }
    lines.join("\n")
}

fn unexpected(op: &str, result: &ToolResult) -> CliError {
    let kind = serde_json::to_value(result)
        .ok()
        .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(str::to_string))
        .unwrap_or_default();
    CliError::new(
        ErrorCode::Internal,
        format!("the workspace answered `{op}` with an unexpected `{kind}` result"),
    )
}

async fn app_check(ctx: &Ctx<'_>, app: &str) -> CliResult<ExitCode> {
    validate_app_ref(app)?;
    if ctx.dry_run {
        return session_plan(ctx, "check", app, &ToolOp::Check);
    }
    let (_opened, session) = cli_session(ctx, app, None).await?;
    let result = session.request(ToolOp::Check, None).await;
    session.close().await;
    match result.map_err(tool_to_cli)? {
        ToolResult::Checked { passed, checks } => {
            let out = json!({ "passed": passed, "checks": checks });
            ctx.emit(&out, |_| {
                let mut lines: Vec<String> = checks
                    .iter()
                    .map(|c| {
                        format!(
                            "[{}] {}{}",
                            if c.passed { "pass" } else { "FAIL" },
                            c.name,
                            if c.detail.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", c.detail)
                            }
                        )
                    })
                    .collect();
                lines.push(if passed {
                    format!("next: agent-devbox app save {app}")
                } else {
                    "next: fix the failing checks, then run check again".into()
                });
                lines.join("\n")
            })?;
            // Like a test runner: the result is printed and a failure exits 1.
            Ok(if passed {
                ExitCode::Ok
            } else {
                ExitCode::Internal
            })
        }
        other => Err(unexpected("check", &other)),
    }
}

async fn app_sync(ctx: &Ctx<'_>, app: &str, force: bool) -> CliResult<ExitCode> {
    validate_app_ref(app)?;
    let op = ToolOp::Sync { force };
    if ctx.dry_run {
        return session_plan(ctx, "sync", app, &op);
    }
    let (_opened, session) = cli_session(ctx, app, None).await?;
    let result = session.request(op, None).await;
    session.close().await;
    match result.map_err(tool_to_cli)? {
        ToolResult::Synced { commit, files } => {
            let next_action = format!("agent-devbox app check {app}");
            let out = json!({ "commit": commit, "files": files, "next_action": next_action });
            ctx.emit(&out, |_| {
                format!(
                    "{app} now shows saved draft {} ({files} files)\nnext: {next_action}",
                    short(&commit)
                )
            })?;
            Ok(ExitCode::Ok)
        }
        other => Err(unexpected("sync", &other)),
    }
}

async fn app_preview(ctx: &Ctx<'_>, app: &str, stop: bool, forward: bool) -> CliResult<ExitCode> {
    validate_app_ref(app)?;
    let op = ToolOp::Preview {
        action: if stop {
            PreviewAction::Stop
        } else {
            PreviewAction::Start
        },
    };
    if ctx.dry_run {
        return session_plan(ctx, "preview", app, &op);
    }
    // A held forward must outlive the idle timer.
    let (_opened, session) = cli_session(ctx, app, None).await?;
    let result = session.request(op, None).await;
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            session.close().await;
            return Err(tool_to_cli(e));
        }
    };
    let ToolResult::Preview {
        running,
        healthy,
        port,
        log_tail,
    } = result
    else {
        session.close().await;
        return Err(unexpected("preview", &result));
    };
    let local_url = session
        .local_port()
        .filter(|_| forward && running)
        .map(|p| format!("http://127.0.0.1:{p}/"));
    let out = json!({
        "running": running,
        "healthy": healthy,
        "port": port,
        "log_tail": log_tail,
        "local_url": local_url,
    });
    let emitted = ctx.emit(&out, |_| {
        let mut lines = vec![format!(
            "preview {}{}",
            if running { "running" } else { "stopped" },
            if running && !healthy {
                " but not answering yet"
            } else {
                ""
            }
        )];
        if !log_tail.is_empty() && running && !healthy {
            lines.push(log_tail.clone());
        }
        match &local_url {
            Some(url) => lines.push(format!("open {url} (forwarding until Ctrl-C)")),
            None if running => lines.push(format!(
                "next: agent-devbox app preview {app} --forward  (opens it on this desktop)"
            )),
            None => {}
        }
        lines.join("\n")
    });
    if emitted.is_ok() && local_url.is_some() {
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    if !session.is_connected() {
                        crate::output::write_stderr_line("the workspace connection closed; the preview forward stopped");
                        break;
                    }
                }
            }
        }
    }
    session.close().await;
    emitted?;
    Ok(ExitCode::Ok)
}

#[derive(Serialize)]
struct AppStopOutput {
    request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved: Option<Value>,
    /// Set when there was nothing to save and the disk now holds this saved draft.
    #[serde(skip_serializing_if = "Option::is_none")]
    synced: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    save_error: Option<ToolError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tree_digest: Option<String>,
    unsaved_work: bool,
    stop: Value,
    next_action: String,
}

async fn app_stop(ctx: &Ctx<'_>, app: &str, message: Option<String>) -> CliResult<ExitCode> {
    validate_app_ref(app)?;
    let request_id = crate::ids::new_request_id();
    if ctx.dry_run {
        let plan = json!({
            "dry_run": true,
            "action": "app_stop",
            "steps": [
                { "method": "POST", "path": path_for(app_routes::APP_OPEN, app) },
                { "tool": ToolOp::Save { request_id: request_id.clone(), message: message.clone() } },
                { "tool": ToolOp::Status },
                { "method": "POST", "path": path_for(app_routes::APP_STOP, app) },
            ],
        });
        ctx.emit(&plan, |_| {
            format!("dry-run: would save {app} in its workspace, then stop the workspace")
        })?;
        return Ok(ExitCode::Ok);
    }

    // Opening a stopped workspace only to stop it would wake it and could mark its disk.
    let status = ctx.client.app_status(app).await?;
    let running = status
        .workspace
        .as_ref()
        .is_some_and(|w| w.desired_state == WorkspaceDesiredState::Running);
    if !running {
        let out = json!({ "already_stopped": true, "app": status.app.slug });
        ctx.emit(&out, |_| format!("{app} is not running; nothing to stop"))?;
        return Ok(ExitCode::Ok);
    }

    let mut saved = None;
    let mut synced = None;
    let mut save_error = None;
    let mut tree_digest = None;
    let mut dirty_after = false;
    match cli_session(ctx, app, None).await {
        Ok((_opened, session)) => {
            let op = ToolOp::Save {
                request_id: request_id.clone(),
                message: Some(message.unwrap_or_else(|| "Save before stopping".into())),
            };
            match session.request(op, None).await {
                Ok(ToolResult::Saved(s)) => saved = Some(s),
                // Nothing to save: the disk is clean at the draft the helper just loaded.
                Ok(ToolResult::Synced { commit, files }) => {
                    synced = Some(json!({ "commit": commit, "files": files }))
                }
                Ok(other) => {
                    save_error = Some(ToolError {
                        reason: "internal".into(),
                        message: unexpected("save", &other).message,
                        hint: None,
                    })
                }
                Err(e) => save_error = Some(e),
            }
            if let Ok(ToolResult::Status {
                tree_digest: digest,
                dirty,
                ..
            }) = session.request(ToolOp::Status, None).await
            {
                tree_digest = Some(digest);
                dirty_after = dirty;
            }
            session.close().await;
        }
        Err(err) => {
            if matches!(
                cli_reason(&err).as_str(),
                reasons::WRITER_SESSION_ACTIVE | reasons::WRITER_SESSION_REPLACED
            ) {
                return Err(err);
            }
            save_error = Some(ToolError {
                reason: cli_reason(&err),
                message: err.message,
                hint: err.hint,
            });
        }
    }

    let stop = ctx
        .client
        .app_stop(
            app,
            &PodStopRequest {
                tree_digest: tree_digest.clone(),
            },
        )
        .await?;
    let unsaved_work = save_error.is_some() || dirty_after;
    let next_action = if unsaved_work {
        format!("The disk keeps the unsaved work. Run `agent-devbox app open {app}` to recover it and save again.")
    } else {
        format!("Resume later with: agent-devbox app open {app}")
    };
    let saved_commit = saved.as_ref().map(|s| s.commit.clone());
    // Measured at its depth in the envelope, leaving room for the fields around it.
    let saved = saved.map(|s| {
        save_summary(&s, Map::new(), |v| {
            let nested = json!({ "ok": true, "data": { "saved": v } });
            serde_json::to_string_pretty(&nested).is_ok_and(|t| t.len() + 2048 <= MAX_STDOUT_BYTES)
        })
    });
    let out = AppStopOutput {
        request_id,
        saved,
        synced,
        save_error,
        tree_digest,
        unsaved_work,
        stop,
        next_action,
    };
    ctx.emit(&out, |o| {
        let synced_commit = o
            .synced
            .as_ref()
            .and_then(|s| s["commit"].as_str())
            .map(str::to_string);
        let head = match (&saved_commit, &o.save_error) {
            (Some(commit), _) if !o.unsaved_work => {
                format!("saved draft {} and stopped {app}", short(commit))
            }
            (None, None) if !o.unsaved_work && synced_commit.is_some() => format!(
                "nothing to save ({app} holds saved draft {}); stopped {app}",
                short(synced_commit.as_deref().unwrap_or_default())
            ),
            (_, Some(e)) => format!(
                "stopped {app}, but the save failed ({}: {}), so the disk holds unsaved work",
                e.reason, e.message
            ),
            _ => {
                format!("stopped {app}; some files were not saved, so the disk holds unsaved work")
            }
        };
        format!("{head}\nnext: {}", o.next_action)
    })?;
    Ok(ExitCode::Ok)
}

// ---------------------------------------------------------------------------------------
// deploy and release
// ---------------------------------------------------------------------------------------

fn format_release(r: &ReleaseView) -> String {
    let mut lines = vec![format!(
        "release {} from {}: build {}{}",
        r.number,
        short(&r.source_commit),
        wire(&r.build),
        r.build_message
            .as_deref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default()
    )];
    lines.push(format!(
        "review: requested {}, observed {}{}",
        wire(&r.dev.requested),
        wire(&r.dev.observed),
        r.dev
            .url
            .as_deref()
            .map(|u| format!(" at {u}"))
            .unwrap_or_default()
    ));
    lines.push(format!(
        "production: requested {}, observed {}{}",
        wire(&r.prod.requested),
        wire(&r.prod.observed),
        r.prod
            .url
            .as_deref()
            .map(|u| format!(" at {u}"))
            .unwrap_or_default()
    ));
    lines.join("\n")
}

pub async fn cmd_deploy(ctx: &Ctx<'_>, command: DeployCommand) -> CliResult<ExitCode> {
    let app = match &command {
        DeployCommand::Dev { app, .. } | DeployCommand::Status { app, .. } => app.clone(),
    };
    deploy_verb(ctx, command)
        .await
        .map_err(|e| explain_cli(e, Some(&app)))
}

async fn deploy_verb(ctx: &Ctx<'_>, command: DeployCommand) -> CliResult<ExitCode> {
    match command {
        DeployCommand::Dev {
            app,
            commit,
            request_id,
        } => {
            validate_app_ref(&app)?;
            if let Some(c) = &commit {
                validate_commit(c)?;
            }
            let req = ReleaseCreateRequest {
                request_id: request_id_or_new(request_id)?,
                commit,
            };
            if ctx.dry_run {
                return ctx.plan(
                    "deploy_dev",
                    "POST",
                    &path_for(app_routes::APP_RELEASES, &app),
                    json!(req),
                );
            }
            let resp = ctx.client.release_create(&app, &req).await?;
            let number = resp
                .get("number")
                .or_else(|| resp.get("release").and_then(|r| r.get("number")))
                .and_then(Value::as_u64);
            let next = match number {
                Some(n) => format!("agent-devbox deploy status {app} --release {n}"),
                None => format!("agent-devbox deploy status {app}"),
            };
            let out = with_next(with_request_id(&req.request_id, &resp), next.clone());
            ctx.emit(&out, |_| {
                format!(
                    "release {} recorded; building a review version\nnext: {next}",
                    number.map(|n| n.to_string()).unwrap_or_else(|| "?".into())
                )
            })?;
            Ok(ExitCode::Ok)
        }
        DeployCommand::Status { app, release } => {
            let view = match release {
                Some(n) => ctx.client.release_show(&app, n).await?,
                None => ctx
                    .client
                    .release_list(&app)
                    .await?
                    .releases
                    .into_iter()
                    .max_by_key(|r| r.number)
                    .ok_or_else(|| {
                        CliError::with_hint(
                            ErrorCode::NotFound,
                            format!("`{app}` has no releases yet"),
                            format!("Run: agent-devbox deploy dev {app}"),
                        )
                    })?,
            };
            ctx.emit(&view, format_release)?;
            Ok(ExitCode::Ok)
        }
    }
}

fn confirmation_output(request_id: &str, c: &ConfirmationRequired, what: &str) -> Value {
    with_next(
        with_request_id(request_id, c),
        format!(
            "Ask the owner to open {} in a browser and confirm. {what} only after confirmation there. Check with: agent-devbox confirm status {}",
            c.confirmation.url, c.confirmation.id
        ),
    )
}

pub async fn cmd_release(ctx: &Ctx<'_>, command: ReleaseCommand) -> CliResult<ExitCode> {
    let app = match &command {
        ReleaseCommand::Request { app, .. }
        | ReleaseCommand::Rollback { app, .. }
        | ReleaseCommand::History { app } => app.clone(),
    };
    release_verb(ctx, command)
        .await
        .map_err(|e| explain_cli(e, Some(&app)))
}

async fn release_verb(ctx: &Ctx<'_>, command: ReleaseCommand) -> CliResult<ExitCode> {
    match command {
        ReleaseCommand::Request {
            app,
            number,
            request_id,
        } => {
            validate_app_ref(&app)?;
            let req = ReleasePromoteRequest {
                request_id: request_id_or_new(request_id)?,
            };
            if ctx.dry_run {
                let path = fill(
                    app_routes::APP_RELEASE_PROMOTE,
                    &[("app", &app), ("number", &number.to_string())],
                );
                return ctx.plan("release_request", "POST", &path, json!(req));
            }
            let c = ctx.client.release_promote(&app, number, &req).await?;
            let out = confirmation_output(
                &req.request_id,
                &c,
                &format!("Release {number} goes to production"),
            );
            ctx.emit(&out, |_| {
                let mut lines = vec![format!(
                    "Release {number} is NOT published yet. It is published only after the owner confirms in a browser."
                )];
                lines.extend(confirmation_lines(&c));
                lines.push(format!(
                    "next: agent-devbox confirm status {}",
                    c.confirmation.id
                ));
                lines.join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
        ReleaseCommand::Rollback {
            app,
            to,
            request_id,
        } => {
            validate_app_ref(&app)?;
            let req = RollbackRequest {
                request_id: request_id_or_new(request_id)?,
                to,
            };
            if ctx.dry_run {
                return ctx.plan(
                    "release_rollback",
                    "POST",
                    &path_for(app_routes::APP_ROLLBACK, &app),
                    json!(req),
                );
            }
            let c = ctx.client.release_rollback(&app, &req).await?;
            let out = confirmation_output(&req.request_id, &c, "Production changes");
            ctx.emit(&out, |_| {
                let mut lines = vec![
                    "Production is NOT rolled back yet. It changes only after the owner confirms in a browser.".to_string(),
                ];
                lines.extend(confirmation_lines(&c));
                lines.push(format!(
                    "next: agent-devbox confirm status {}",
                    c.confirmation.id
                ));
                lines.join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
        ReleaseCommand::History { app } => {
            let list = ctx.client.release_list(&app).await?;
            ctx.emit(&list, |l| {
                if l.releases.is_empty() {
                    return format!("no releases\nnext: agent-devbox deploy dev {app}");
                }
                l.releases
                    .iter()
                    .map(|r| format_release(r).replace('\n', "; "))
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
    }
}

// ---------------------------------------------------------------------------------------
// access and confirm
// ---------------------------------------------------------------------------------------

fn scope_for(review: Option<u32>) -> AccessScope {
    match review {
        Some(release) => AccessScope::Review { release },
        None => AccessScope::Prod,
    }
}

fn scope_words(scope: &AccessScope) -> String {
    match scope {
        AccessScope::Prod => "production".into(),
        AccessScope::Review { release } => format!("review of release {release}"),
    }
}

fn validate_principals(principals: &[String]) -> CliResult<()> {
    for p in principals {
        if p.trim().is_empty() || p.len() > 256 || p.chars().any(char::is_control) {
            return Err(CliError::new(
                ErrorCode::InvalidInput,
                format!("invalid principal `{p}`"),
            ));
        }
    }
    Ok(())
}

fn format_access_change(resp: &AccessChangeResponse, added: bool) -> String {
    let mut lines = Vec::new();
    for g in &resp.removed {
        lines.push(format!(
            "removed {} from {}",
            g.display_name,
            scope_words(&g.scope)
        ));
    }
    for still in &resp.still_allowed_via {
        if still.allowed {
            lines.push(format!(
                "{} can still open it via {}",
                still.display_name,
                still.via.join(", ")
            ));
        }
    }
    if let Some(pending) = &resp.pending {
        lines.push(
            "Nobody new can open it yet: access is added only after confirmation in a browser."
                .into(),
        );
        lines.extend(confirmation_lines(pending));
        lines.push(format!(
            "next: agent-devbox confirm status {}",
            pending.confirmation.id
        ));
    } else if added {
        lines.push("no confirmation was returned; check with agent-devbox access list".into());
    }
    lines.push(format!("access revision {}", resp.access_revision));
    lines.join("\n")
}

pub async fn cmd_access(ctx: &Ctx<'_>, command: AccessCommand) -> CliResult<ExitCode> {
    let app = match &command {
        AccessCommand::List { app }
        | AccessCommand::Check { app, .. }
        | AccessCommand::Grant { app, .. }
        | AccessCommand::Revoke { app, .. } => app.clone(),
    };
    access_verb(ctx, command)
        .await
        .map_err(|e| explain_cli(e, Some(&app)))
}

async fn access_verb(ctx: &Ctx<'_>, command: AccessCommand) -> CliResult<ExitCode> {
    match command {
        AccessCommand::List { app } => {
            let list = ctx.client.access_list(&app).await?;
            ctx.emit(&list, |l| {
                let mut lines = vec![format!("owner: {}", l.owner_upn)];
                for g in &l.grants {
                    lines.push(format!(
                        "{} ({}) {}{}",
                        g.display_name,
                        wire(&g.principal_kind),
                        scope_words(&g.scope),
                        g.expires_at
                            .map(|t| format!(", expires {}", t.to_rfc3339()))
                            .unwrap_or_default()
                    ));
                }
                if l.grants.is_empty() {
                    lines.push("no viewers".into());
                }
                lines.join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
        AccessCommand::Check {
            app,
            principal,
            review,
        } => {
            validate_principals(std::slice::from_ref(&principal))?;
            let scope = scope_for(review);
            let resp = ctx.client.access_check(&app, &principal, scope).await?;
            ctx.emit(&resp, |r| {
                format!(
                    "{} {} open {}: {}",
                    r.display_name,
                    if r.allowed { "can" } else { "cannot" },
                    scope_words(&r.scope),
                    r.via.join(", ")
                )
            })?;
            Ok(if resp.allowed {
                ExitCode::Ok
            } else {
                ExitCode::SetupOrAccess
            })
        }
        AccessCommand::Grant {
            app,
            principals,
            review,
            request_id,
        } => access_change(ctx, &app, principals, Vec::new(), review, request_id).await,
        AccessCommand::Revoke {
            app,
            principals,
            review,
            request_id,
        } => access_change(ctx, &app, Vec::new(), principals, review, request_id).await,
    }
}

async fn access_change(
    ctx: &Ctx<'_>,
    app: &str,
    add: Vec<String>,
    remove: Vec<String>,
    review: Option<u32>,
    request_id: Option<String>,
) -> CliResult<ExitCode> {
    validate_app_ref(app)?;
    validate_principals(&add)?;
    validate_principals(&remove)?;
    let added = !add.is_empty();
    let req = AccessChangeRequest {
        request_id: request_id_or_new(request_id)?,
        scope: scope_for(review),
        add,
        remove,
    };
    let action = if added {
        "access_grant"
    } else {
        "access_revoke"
    };
    if ctx.dry_run {
        return ctx.plan(
            action,
            "POST",
            &path_for(app_routes::APP_ACCESS, app),
            json!(req),
        );
    }
    let resp = ctx.client.access_change(app, &req).await?;
    let mut out = with_request_id(&req.request_id, &resp);
    if let Some(pending) = &resp.pending {
        out = with_next(
            out,
            format!(
                "Ask the owner to open {} in a browser and confirm. Nobody is added until then.",
                pending.confirmation.url
            ),
        );
    }
    ctx.emit(&out, |_| format_access_change(&resp, added))?;
    Ok(ExitCode::Ok)
}

pub async fn cmd_confirm(ctx: &Ctx<'_>, command: ConfirmCommand) -> CliResult<ExitCode> {
    confirm_verb(ctx, command)
        .await
        .map_err(|e| explain_cli(e, None))
}

async fn confirm_verb(ctx: &Ctx<'_>, command: ConfirmCommand) -> CliResult<ExitCode> {
    match command {
        ConfirmCommand::Status { id } => {
            let view = ctx.client.confirmation(&id).await?;
            ctx.emit(&view, format_confirmation)?;
            Ok(ExitCode::Ok)
        }
    }
}

fn format_confirmation(c: &ConfirmationView) -> String {
    let state = wire(&c.state);
    let mut text = format!("{} ({state}): {}", c.id, c.summary);
    match &c.decided_by_upn {
        Some(by) => text.push_str(&format!("\ndecided by {by}")),
        None => text.push_str(&format!(
            "\nconfirm at {} before {}",
            c.url,
            c.expires_at.to_rfc3339()
        )),
    }
    text
}

// ---------------------------------------------------------------------------------------
// admin
// ---------------------------------------------------------------------------------------

pub async fn cmd_admin(ctx: &Ctx<'_>, command: AdminCommand) -> CliResult<ExitCode> {
    let app = match &command {
        AdminCommand::Pause { app, .. } | AdminCommand::Resume { app } => Some(app.clone()),
        _ => None,
    };
    admin_verb(ctx, command)
        .await
        .map_err(|e| explain_cli(e, app.as_deref()))
}

async fn admin_verb(ctx: &Ctx<'_>, command: AdminCommand) -> CliResult<ExitCode> {
    match command {
        AdminCommand::Apps => {
            let list = ctx.client.admin_apps().await?;
            ctx.emit(&list, |l| {
                if l.apps.is_empty() {
                    return "no apps".into();
                }
                l.apps
                    .iter()
                    .map(|r| {
                        format!(
                            "{}  {}  {}  owner {}  repo {}  live {}  reviews {}  prod grants {}  held {}",
                            r.app.id,
                            r.app.slug,
                            wire(&r.app.state),
                            r.app.owner_upn,
                            r.repo_full_name,
                            r.live.as_ref().map(|l| l.number.to_string()).unwrap_or_else(|| "-".into()),
                            r.reviews,
                            r.prod_grants,
                            r.held_volumes
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
        AdminCommand::Pause { app, reason } => {
            validate_app_ref(&app)?;
            non_empty("reason", &reason)?;
            let req = AdminPauseRequest { reason };
            if ctx.dry_run {
                return ctx.plan(
                    "admin_pause",
                    "POST",
                    &path_for(app_routes::ADMIN_APP_PAUSE, &app),
                    json!(req),
                );
            }
            let resp = ctx.client.admin_pause(&app, &req).await?;
            ctx.emit(&resp, |_| {
                format!("paused {app}: viewers are denied at once\nnext: agent-devbox admin resume {app}")
            })?;
            Ok(ExitCode::Ok)
        }
        AdminCommand::Resume { app } => {
            validate_app_ref(&app)?;
            if ctx.dry_run {
                return ctx.plan(
                    "admin_resume",
                    "POST",
                    &path_for(app_routes::ADMIN_APP_RESUME, &app),
                    Value::Null,
                );
            }
            let resp = ctx.client.admin_resume(&app).await?;
            ctx.emit(&resp, |_| format!("resumed {app}"))?;
            Ok(ExitCode::Ok)
        }
        AdminCommand::Held => {
            let list = ctx.client.admin_held().await?;
            ctx.emit(&list, |l| {
                if l.held.is_empty() {
                    return "no held disks".into();
                }
                l.held
                    .iter()
                    .map(|h| {
                        format!(
                            "{}  app {}  owner {}  {}  until {}  {}",
                            h.workspace_id,
                            h.app_id,
                            h.owner_upn,
                            wire(&h.disk_state),
                            h.held_until.to_rfc3339(),
                            h.reason
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
        AdminCommand::HeldRelease {
            workspace_id,
            action,
            days,
            reason,
        } => {
            validate_workspace_id(&workspace_id)?;
            non_empty("reason", &reason)?;
            let action = match action {
                HeldActionArg::Discard => HeldAction::Discard,
                HeldActionArg::Extend => HeldAction::Extend,
                HeldActionArg::Return => HeldAction::Return,
            };
            if days.is_some() != (action == HeldAction::Extend) {
                return Err(CliError::new(
                    ErrorCode::InvalidInput,
                    "--days is required with --action extend and not allowed otherwise",
                ));
            }
            let req = HeldReleaseRequest {
                action,
                days,
                reason,
            };
            if ctx.dry_run {
                let path = fill(
                    app_routes::ADMIN_HELD_RELEASE,
                    &[("workspace_id", &workspace_id)],
                );
                return ctx.plan("admin_held_release", "POST", &path, json!(req));
            }
            let resp = ctx.client.admin_held_release(&workspace_id, &req).await?;
            ctx.emit(&resp, |_| {
                format!("{workspace_id}: {} done", wire(&req.action))
            })?;
            Ok(ExitCode::Ok)
        }
        AdminCommand::Reconcile { after_restore } => {
            if ctx.dry_run {
                let path = if after_restore {
                    format!("{}?after_restore=true", app_routes::ADMIN_RECONCILE)
                } else {
                    app_routes::ADMIN_RECONCILE.to_string()
                };
                return ctx.plan("admin_reconcile", "POST", &path, Value::Null);
            }
            let report = ctx.client.admin_reconcile(after_restore).await?;
            ctx.emit(&report, |r| {
                let mut lines = vec![
                    format!("apps rediscovered: {}", r.apps_rediscovered.len()),
                    format!("drafts advanced: {}", r.drafts_advanced.len()),
                    format!("releases rediscovered: {}", r.releases_rediscovered.len()),
                    format!("grants unproven (suspended): {}", r.grants_unproven.len()),
                    format!("confirmations invalidated: {}", r.confirmations_invalidated),
                ];
                lines.extend(r.notes.iter().cloned());
                lines.join("\n")
            })?;
            Ok(ExitCode::Ok)
        }
    }
}

#[test]
fn plain_output_is_bounded() {
    let long = "x".repeat(MAX_STDOUT_BYTES * 2);
    let bounded = bound_plain(long);
    assert!(bounded.len() <= MAX_STDOUT_BYTES);
    assert!(bounded.ends_with("use --json for the full result"));
}
