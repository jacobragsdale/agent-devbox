//! The commands a builder's agent uses: make an app, get its files, push changes, show them
//! to people, publish and go back.
//!
//! Each works from inside the app's folder without naming the app. Each answers in plain
//! text that ends with the one next step. Nothing here confirms anything: a person does
//! that in a browser, and the answer carries the link.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_devbox_protocol::{
    limits, reasons, AccessListResponse, AccessScope, AppStatus, AppSummary, BuildStatus,
    ErrorCode, ExitCode, ObservedState, PreviewCheckState, PreviewState, PreviewView, RejectedFile,
    ReleaseView, RequestedState, SaveResponse, SaveStatus,
};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::apps::{confirmation_lines, minute, scope_words, short};
use crate::args::AppArg;
use crate::commands::Ctx;
use crate::error::{CliError, CliResult};
use crate::folder::{self, Collected, FolderState, LeftOut, Merged, PendingSave};
use crate::ids::{new_request_id, validate_app_ref};
use crate::ops;

/// How long `push` waits for the page, the picture and the checks.
const PREVIEW_WAIT: Duration = Duration::from_secs(150);
/// How long `share` and `publish` wait for a release to be up.
const RELEASE_WAIT: Duration = Duration::from_secs(100);
const RELEASE_POLL: Duration = Duration::from_secs(2);
const PENDING_CREATE_FILE: &str = "pending-create.json";

type Here = (PathBuf, FolderState);

fn cwd() -> CliResult<PathBuf> {
    std::env::current_dir().map_err(|e| {
        CliError::new(
            ErrorCode::RuntimeError,
            format!("could not read the current folder: {e}"),
        )
    })
}

/// The app folder this runs in. Its address must be the configured one: a folder never
/// decides where sign-in goes.
fn here(ctx: &Ctx<'_>) -> CliResult<Option<Here>> {
    let found = FolderState::find(&cwd()?)?;
    if let Some((root, state)) = &found {
        let server = ctx.client.base_url().as_str();
        if state.server != server {
            return Err(CliError::with_hint(
                ErrorCode::InvalidInput,
                format!(
                    "`{}` belongs to an app on {}, but this command uses {server}",
                    root.display(),
                    state.server
                ),
                "Unset AGENT_DEVBOX_URL and leave out --url, or run this somewhere else.",
            ));
        }
    }
    Ok(found)
}

/// The app a command is about, and its folder when this runs inside it.
struct Target {
    app: String,
    folder: Option<Here>,
}

async fn target(ctx: &Ctx<'_>, app: &AppArg) -> CliResult<Target> {
    let here = here(ctx)?;
    let Some(name) = app.app.as_deref().or(app.app_option.as_deref()) else {
        return match here {
            Some((root, state)) => Ok(Target {
                app: state.app_id.clone(),
                folder: Some((root, state)),
            }),
            None => Err(CliError::with_hint(
                ErrorCode::InvalidInput,
                "which app? this is not an app's folder",
                "Run this inside the app's folder, or name the app. `agent-devbox list` shows the apps.",
            )),
        };
    };
    let app = resolve(ctx, name).await?;
    let folder = here.filter(|(_, s)| s.slug == app || s.app_id == app);
    Ok(Target { app, folder })
}

/// An app by its short name or ID, or by words from its name when only one app has them.
async fn resolve(ctx: &Ctx<'_>, name: &str) -> CliResult<String> {
    let name = name.trim();
    if validate_app_ref(name).is_ok() {
        return Ok(name.to_string());
    }
    let found = ctx.client.app_list(Some(name)).await?.apps;
    match found.as_slice() {
        [one] => Ok(one.slug.clone()),
        [] => Err(CliError::with_hint(
            ErrorCode::NotFound,
            format!("no app is called `{name}`"),
            "Run `agent-devbox list` to see the apps and their short names.",
        )),
        many => Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!(
                "several apps match `{name}`:\n{}",
                many.iter().map(app_line).collect::<Vec<_>>().join("\n")
            ),
            "Ask which one is meant, then use its short name (the first word of the line).",
        )),
    }
}

fn app_line(a: &AppSummary) -> String {
    let live = match a.live_release {
        Some(n) => format!("published (release {n})"),
        None => "not published".into(),
    };
    let paused = if a.state == agent_devbox_protocol::AppState::Paused {
        ", paused by an administrator"
    } else {
        ""
    };
    format!(
        "{}  \u{201c}{}\u{201d}: {} [{live}{paused}]",
        a.slug, a.name, a.purpose
    )
}

fn say_paths(paths: &[String]) -> String {
    const SHOWN: usize = 12;
    let mut text = paths
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > SHOWN {
        text.push_str(&format!(" and {} more", paths.len() - SHOWN));
    }
    text
}

fn dry(ctx: &Ctx<'_>, action: &str, plan: Value, text: String) -> CliResult<ExitCode> {
    let data = json!({ "dry_run": true, "action": action, "plan": plan });
    ctx.show(&data, |_| format!("dry-run: {text}"))
}

fn finish(ctx: &Ctx<'_>, mut data: Value, mut lines: Vec<String>, next: String) -> CliResult<()> {
    lines.push(format!("next: {next}"));
    if let Value::Object(map) = &mut data {
        map.insert("next_action".into(), json!(next));
    }
    ctx.emit(&data, |_| lines.join("\n"))
}

// ---------------------------------------------------------------------------------------
// list, create
// ---------------------------------------------------------------------------------------

pub async fn list(ctx: &Ctx<'_>, words: &[String]) -> CliResult<ExitCode> {
    let words = words.join(" ");
    let mut apps = ctx.client.app_list(Some(&words)).await?.apps;
    let mut lines = Vec::new();
    if apps.is_empty() && !words.is_empty() {
        apps = ctx.client.app_list(None).await?.apps;
        if !apps.is_empty() {
            lines.push(format!("No app matches \u{201c}{words}\u{201d}. All apps:"));
        }
    }
    lines.extend(apps.iter().map(app_line));
    let next = if apps.is_empty() {
        lines.push("No apps yet.".into());
        "agent-devbox create \"<name>\" --purpose \"<one sentence>\""
    } else {
        "agent-devbox pull <short name> gets an app's files, so you can change it"
    };
    finish(ctx, json!({ "apps": apps }), lines, next.into())?;
    Ok(ExitCode::Ok)
}

/// The one environment this person may use, when `--env` is left out.
async fn only_env(ctx: &Ctx<'_>) -> CliResult<String> {
    let envs = ctx.client.env_list().await?.envs;
    let mut allowed = Vec::new();
    let mut denied = Vec::new();
    let mut unknown = None;
    for env in &envs {
        // One that cannot be checked, such as one whose directory is not connected, must not
        // keep a person out of the others.
        match ctx.client.env_check(&env.id).await {
            Ok(check) if check.allowed => allowed.push(env),
            Ok(check) => denied.push(check),
            Err(e) => unknown = Some(e),
        }
    }
    if let (true, Some(e)) = (allowed.is_empty(), unknown) {
        return Err(e);
    }
    match (allowed.as_slice(), denied.as_slice()) {
        ([one], _) => Ok(one.id.clone()),
        ([], []) => Err(CliError::with_hint(
            ErrorCode::SetupRequired,
            "this service has no environment to make apps in",
            "Tell the platform team.",
        )),
        ([], denied) => Err(CliError::with_hint(
            ErrorCode::AccessDenied,
            format!(
                "you do not have access to make apps yet:\n{}",
                denied
                    .iter()
                    .map(|d| format!(
                        "  {}: needs {}. Ask at {} ({})",
                        d.env_id,
                        d.missing_groups
                            .iter()
                            .map(|g| g.name.as_str())
                            .collect::<Vec<_>>()
                            .join(" or "),
                        d.request_url,
                        d.request_instructions
                    ))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
            "Give the person the request link. Nothing else gets around this.",
        )),
        (many, _) => Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!(
                "you can make apps in more than one place:\n{}",
                many.iter()
                    .map(|e| format!("  {}  {}: {}", e.id, e.name, e.description))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
            "Ask which one fits, then run this again with --env <id>.",
        )),
    }
}

/// A create whose answer was not seen. The same words again finish it instead of making a
/// second app.
#[derive(Serialize, Deserialize)]
struct PendingCreate {
    key: String,
    request_id: String,
}

fn create_request_id(state_dir: &Path, key: &str) -> CliResult<String> {
    let path = state_dir.join(PENDING_CREATE_FILE);
    let earlier = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PendingCreate>(&raw).ok())
        .filter(|p| p.key == key);
    if let Some(earlier) = earlier {
        return Ok(earlier.request_id);
    }
    let pending = PendingCreate {
        key: key.to_string(),
        request_id: new_request_id(),
    };
    let write = std::fs::create_dir_all(state_dir)
        .and_then(|()| std::fs::write(&path, json!(pending).to_string()));
    write.map_err(|e| {
        CliError::new(
            ErrorCode::RuntimeError,
            format!("could not write `{}`: {e}", path.display()),
        )
    })?;
    Ok(pending.request_id)
}

pub struct Create {
    pub name: String,
    pub purpose: String,
    pub env: Option<String>,
    pub folder: Option<PathBuf>,
}

pub async fn create(ctx: &Ctx<'_>, req: Create) -> CliResult<ExitCode> {
    if let Some((root, state)) = here(ctx)? {
        return Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("this folder already holds the app `{}` ({})", state.slug, root.display()),
            "To change that app, edit its files and run `agent-devbox push`. To make another app, go to a folder outside it first.",
        ));
    }
    if let Some(folder) = &req.folder {
        ensure_free(folder)?;
    }
    let env = match req.env {
        Some(env) => env,
        None => only_env(ctx).await?,
    };
    let key = folder::sha(
        json!([ctx.client.base_url().as_str(), req.name, req.purpose, env])
            .to_string()
            .as_bytes(),
    );
    if ctx.dry_run {
        let text = format!("would create \u{201c}{}\u{201d} in {env}", req.name);
        return dry(
            ctx,
            "create",
            json!({ "name": req.name, "env_id": env }),
            text,
        );
    }
    let request_id = create_request_id(ctx.state_dir, &key)?;
    let change = ops::app_create(req.name, req.purpose, env, request_id)?;
    let made = change.send(ctx.client).await?;
    let _ = std::fs::remove_file(ctx.state_dir.join(PENDING_CREATE_FILE));
    let app = made.app;
    let root = match req.folder {
        Some(folder) => folder,
        None => cwd()?.join(&app.slug),
    };
    let fetched = async {
        ensure_free(&root)?;
        fetch_new(ctx, &app.id, &root).await
    };
    fetched.await.map_err(|mut e| {
        e.message = format!("the app `{}` was made, but its files are not here yet: {}", app.slug, e.message);
        e.hint = Some(format!(
            "Do not create it again. Get its files with `agent-devbox pull {} --folder <new folder>`.",
            app.slug
        ));
        e
    })?;
    let lines = vec![
        format!("Made \u{201c}{}\u{201d} ({}). It starts as a working sample dashboard, and only its owner can open it.", app.name, app.slug),
        format!("Its files are in {}", root.display()),
    ];
    let next = "go to that folder, read AGENTS.md, change the files, then run `agent-devbox push`";
    finish(
        ctx,
        json!({ "app": app, "folder": root }),
        lines,
        next.into(),
    )?;
    Ok(ExitCode::Ok)
}

// ---------------------------------------------------------------------------------------
// pull
// ---------------------------------------------------------------------------------------

fn ensure_free(folder: &Path) -> CliResult<()> {
    let taken = folder.exists()
        && !std::fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_none());
    if taken {
        return Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            format!("`{}` already exists and is not empty", folder.display()),
            "Choose another folder with --folder.",
        ));
    }
    Ok(())
}

async fn fetch_new(ctx: &Ctx<'_>, app: &str, root: &Path) -> CliResult<FolderState> {
    let status = ctx.client.app_status(app).await?;
    let snapshot = ctx.client.folder_source(&status.app.id, None).await?;
    let mut state = FolderState {
        app_id: status.app.id,
        slug: status.app.slug,
        name: status.app.name,
        server: ctx.client.base_url().to_string(),
        commit: String::new(),
        files: BTreeMap::new(),
        executable: BTreeSet::new(),
        managed: BTreeSet::new(),
        reference: BTreeSet::new(),
        conflicts: BTreeSet::new(),
        pending: None,
    };
    std::fs::create_dir_all(root).map_err(|e| {
        CliError::new(
            ErrorCode::RuntimeError,
            format!("could not create `{}`: {e}", root.display()),
        )
    })?;
    folder::write_new(root, &mut state, &snapshot)?;
    Ok(state)
}

pub async fn pull(ctx: &Ctx<'_>, app: &AppArg, folder: Option<PathBuf>) -> CliResult<ExitCode> {
    let t = target(ctx, app).await?;
    if let (Some(here), None) = (t.folder, &folder) {
        return pull_here(ctx, here).await;
    }
    let slug = ctx.client.app_status(&t.app).await?.app.slug;
    let root = match folder {
        Some(folder) => folder,
        None => cwd()?.join(&slug),
    };
    // The folder of this app is brought up to date, wherever this runs.
    if let Some((found, state)) = FolderState::find(&root)? {
        let same = state.slug == slug && state.server == ctx.client.base_url().as_str();
        if !same {
            return Err(CliError::with_hint(
                ErrorCode::InvalidInput,
                format!(
                    "`{}` is inside the folder of the app `{}`",
                    root.display(),
                    state.slug
                ),
                "Go to a folder outside it, or choose one with --folder.",
            ));
        }
        return pull_here(ctx, (found, state)).await;
    }
    ensure_free(&root)?;
    if ctx.dry_run {
        let text = format!("would put `{slug}` in {}", root.display());
        return dry(ctx, "pull", json!({ "folder": root }), text);
    }
    let state = fetch_new(ctx, &t.app, &root).await?;
    let lines = vec![format!(
        "The files of \u{201c}{}\u{201d} are in {}",
        state.name,
        root.display()
    )];
    let next = "go to that folder, read AGENTS.md and PROJECT.md, change the files, then run `agent-devbox push`";
    let data = json!({ "app": state.slug, "folder": root, "commit": state.commit });
    finish(ctx, data, lines, next.into())?;
    Ok(ExitCode::Ok)
}

async fn pull_here(ctx: &Ctx<'_>, (root, mut state): Here) -> CliResult<ExitCode> {
    let newest = ctx.client.folder_source(&state.app_id, None).await?;
    let merged = if newest.commit == state.commit {
        Merged::default()
    } else {
        let base = ctx
            .client
            .folder_source(&state.app_id, Some(&state.commit))
            .await?;
        if ctx.dry_run {
            let text = "would bring in the newer saved version".into();
            return dry(
                ctx,
                "pull",
                json!({ "from": state.commit, "to": newest.commit }),
                text,
            );
        }
        folder::merge(&root, &mut state, &base, &newest)?
    };
    let changes = state.changes(&state.collect(&root)?);
    let mut lines = Vec::new();
    if merged == Merged::default() {
        lines.push("This folder already has the newest saved version.".into());
    } else {
        lines.push("Brought in the newer saved version.".into());
        for (what, paths) in [
            ("updated", &merged.updated),
            ("combined with your changes", &merged.combined),
        ] {
            if !paths.is_empty() {
                lines.push(format!("{what}: {}", say_paths(paths)));
            }
        }
        lines.extend(merged.notes.iter().cloned());
    }
    let conflicts: Vec<String> = state.conflicts.iter().cloned().collect();
    let next = if !conflicts.is_empty() {
        lines.push(format!("changed in both places: {}", say_paths(&conflicts)));
        "open each file changed in both places, keep what is right from the two versions between the <<<<<<< and >>>>>>> lines, delete those marker lines, then run `agent-devbox push`"
    } else if !changes.is_empty() {
        lines.push(format!("not pushed yet: {}", say_paths(&changes)));
        "run `agent-devbox push`"
    } else {
        "change the files, then run `agent-devbox push`"
    };
    let data = json!({ "app": state.slug, "folder": root, "commit": state.commit, "merged": merged, "changes": changes });
    finish(ctx, data, lines, next.into())?;
    Ok(if conflicts.is_empty() {
        ExitCode::Ok
    } else {
        ExitCode::Conflict
    })
}

// ---------------------------------------------------------------------------------------
// push
// ---------------------------------------------------------------------------------------

fn need_folder(here: Option<Here>, app: &str) -> CliResult<Here> {
    here.ok_or_else(|| {
        CliError::with_hint(
            ErrorCode::InvalidInput,
            "this is not an app's folder, so there is nothing to push",
            format!("Go to the app's folder. If it is not on this computer, get it with `agent-devbox pull {app}`."),
        )
    })
}

fn settle_first(conflicts: &[String]) -> CliError {
    CliError::with_hint(
        ErrorCode::Conflict,
        format!("these files still hold two versions: {}", conflicts.join(", ")),
        "Open each, keep what is right from the parts between the <<<<<<< and >>>>>>> lines, delete those marker lines, then push again.",
    )
}

/// True when the server decided against a save. Only a lost answer keeps the save's ID.
fn is_refusal(e: &CliError) -> bool {
    e.detail("reason") != Some(reasons::APP_BUSY)
        && (e.details.is_some() || e.code.exit_code() == ExitCode::Usage)
}

/// Saves what the folder holds now. A save whose answer was lost is asked for again with its
/// own ID first, so nothing is ever saved twice.
async fn save(
    ctx: &Ctx<'_>,
    root: &Path,
    state: &mut FolderState,
    now: &Collected,
    message: Option<String>,
) -> CliResult<SaveResponse> {
    let digest = folder::digest(now);
    if let Some(earlier) = state.pending.clone().filter(|p| p.digest != digest) {
        let again = ctx
            .client
            .save(
                &state.app_id,
                &state.save_request(&earlier.request_id, now, message.clone()),
            )
            .await;
        match again {
            // Either the earlier save, or this one under its ID. The saved files say which.
            Ok(done) => {
                let saved = ctx
                    .client
                    .folder_source(&state.app_id, Some(&done.commit))
                    .await?;
                state.rebase_on(&saved)?;
            }
            // The earlier one never finished, and never will.
            Err(e) if is_refusal(&e) => state.pending = None,
            Err(e) => return Err(e),
        }
        state.save(root)?;
    }
    if state.pending.is_none() {
        state.pending = Some(PendingSave {
            request_id: new_request_id(),
            digest,
        });
        state.save(root)?;
    }
    let id = state
        .pending
        .as_ref()
        .map(|p| p.request_id.clone())
        .unwrap_or_default();
    let answer = ctx
        .client
        .save(&state.app_id, &state.save_request(&id, now, message))
        .await;
    match answer {
        Ok(done) => {
            state.saved_as(&done.commit, now, &done.rejected);
            state.save(root)?;
            Ok(done)
        }
        Err(mut e) => {
            if is_refusal(&e) {
                state.pending = None;
                state.save(root)?;
            }
            if e.detail("reason") == Some(reasons::SAVE_PARENT_MISMATCH) {
                e.message = "nothing was pushed: this app has newer saved work, from another computer or chat".into();
                e.hint = Some(
                    "Run `agent-devbox pull` to bring it in. Your changes stay. Then push again."
                        .into(),
                );
            }
            Err(e)
        }
    }
}

pub async fn push(ctx: &Ctx<'_>, message: Option<String>) -> CliResult<ExitCode> {
    let (root, mut state) = need_folder(here(ctx)?, "<app>")?;
    let now = state.collect(&root)?;
    let conflicts = state.unresolved(&now);
    if !conflicts.is_empty() {
        return Err(settle_first(&conflicts));
    }
    let changes = state.changes(&now);
    if ctx.dry_run {
        let mut lines = vec![match changes.as_slice() {
            [] => "nothing changed since the last push".into(),
            some => format!("would push {}", say_paths(some)),
        }];
        let not_saved = |s: &RejectedFile| format!("would NOT be saved: {}: {}", s.path, s.detail);
        lines.extend(now.skipped.iter().map(not_saved));
        lines.extend(left_out_lines(&now.left_out));
        let data = json!({
            "changes": changes, "rejected": now.skipped, "left_out": now.left_out,
        });
        return dry(ctx, "push", data, lines.join("\n"));
    }
    if now.files.is_empty() {
        return Err(CliError::with_hint(
            ErrorCode::InvalidInput,
            "every file of the app is gone from this folder, so nothing was pushed",
            "Get them back with `agent-devbox pull <app> --folder <new folder>`.",
        ));
    }
    let saved = if changes.is_empty() && state.pending.is_none() && now.skipped.is_empty() {
        None
    } else {
        Some(save(ctx, &root, &mut state, &now, message).await?)
    };
    let rejected = saved
        .as_ref()
        .map(|s| s.rejected.clone())
        .unwrap_or_default();
    let mut lines = vec![match saved.as_ref().map(|s| s.status) {
        None | Some(SaveStatus::Unchanged) => {
            "No file changed, so nothing new was saved.".to_string()
        }
        Some(_) => format!("Saved. {}", say_paths(&changes)),
    }];
    for r in &rejected {
        let line = r.line.map(|n| format!(" (line {n})")).unwrap_or_default();
        lines.push(format!("NOT SAVED: {}{line}: {}", r.path, r.detail));
    }
    lines.extend(left_out_lines(&now.left_out));

    let shown = run_and_show(ctx, &root, &state, &mut lines).await?;
    let next = if !rejected.is_empty() {
        "fix the files marked NOT SAVED and push again".into()
    } else {
        after_push(&shown)
    };
    let data = json!({
        "app": state.slug,
        "commit": state.commit,
        "saved": saved.is_some_and(|s| s.status != SaveStatus::Unchanged),
        "changes": changes,
        "rejected": rejected,
        "left_out": now.left_out,
        "preview": shown.preview,
        "screenshot": shown.screenshot,
    });
    finish(ctx, data, lines, next)?;
    Ok(if rejected.is_empty() {
        shown.exit_code()
    } else {
        ExitCode::CheckFailed
    })
}

/// What became of the version a folder holds.
#[derive(Default)]
struct Shown {
    preview: Option<PreviewView>,
    screenshot: Option<PathBuf>,
    /// The preview shows newer work, so nothing was learned about this version.
    overtaken: bool,
}

impl Shown {
    fn exit_code(&self) -> ExitCode {
        match &self.preview {
            _ if self.overtaken => ExitCode::Conflict,
            Some(p) if p.platform_failure => ExitCode::Internal,
            Some(p) if is_failed(p) => ExitCode::CheckFailed,
            _ => ExitCode::Ok,
        }
    }
}

/// Runs the version the folder holds, and says what became of it.
async fn run_and_show(
    ctx: &Ctx<'_>,
    root: &Path,
    state: &FolderState,
    lines: &mut Vec<String>,
) -> CliResult<Shown> {
    let mut shown = Shown::default();
    match ctx.client.preview_start(&state.app_id, &state.commit).await {
        Ok(_) => {
            let p = wait_for_preview(ctx, state).await?;
            shown.overtaken = p.commit != state.commit;
            shown.preview = (!shown.overtaken).then_some(p);
        }
        Err(e) if e.detail("reason") == Some(reasons::SAVE_PARENT_MISMATCH) => {
            shown.overtaken = true;
        }
        Err(e) if e.code == ErrorCode::SetupRequired => {
            lines.push(format!("There is no preview: {}", e.message));
        }
        Err(e) => lines.push(format!(
            "Your changes are saved, but the preview could not start: {}",
            e.message
        )),
    }
    if shown.overtaken {
        lines.push("Newer work was pushed from another computer or chat. The preview shows that, and this folder's version was NOT checked.".into());
    }
    if let Some(p) = &shown.preview {
        lines.extend(preview_lines(p));
        if p.has_screenshot {
            let shot = ctx.client.preview_screenshot(&state.app_id).await?;
            // Not a picture of work pushed since.
            if shot.commit == p.commit {
                let png = STANDARD
                    .decode(&shot.png_b64)
                    .map_err(|e| CliError::new(ErrorCode::Internal, format!("bad picture: {e}")))?;
                let path = folder::write_screenshot(root, &png)?;
                lines.push(format!("picture of the page: {}", path.display()));
                shown.screenshot = Some(path);
            }
        }
    }
    Ok(shown)
}

fn left_out_lines(left_out: &[LeftOut]) -> Vec<String> {
    left_out
        .iter()
        .map(|l| format!("left out: {} ({})", l.path, l.why))
        .collect()
}

fn is_failed(p: &PreviewView) -> bool {
    p.state == PreviewState::Failed
        || p.checks
            .iter()
            .any(|c| c.state == PreviewCheckState::Failed)
}

fn after_push(shown: &Shown) -> String {
    match &shown.preview {
        _ if shown.overtaken => "run `agent-devbox pull` to bring the newer work in, then push again".into(),
        None => "tell the person what changed, in plain words".into(),
        Some(p) if p.platform_failure => "wait a minute and run `agent-devbox push` again. If it fails the same way, tell the person that their work is saved and that whoever runs Agent Devbox must look at it".into(),
        Some(p) if is_failed(p) => "fix what failed, then run `agent-devbox push` again. Do not tell the person it works yet".into(),
        Some(p) if p.state == PreviewState::Waiting => "run `agent-devbox status` in a minute. If it still says that the preview has not started, tell the person that their work is saved and that whoever runs Agent Devbox must look at it".into(),
        Some(p) if !p.finished => "run `agent-devbox status` in a few seconds to see the rest".into(),
        Some(p) => format!(
            "{}then tell the person what changed and give them {}. When they are happy with it, offer to share or publish it",
            if shown.screenshot.is_some() { "look at the picture to see that it is right, " } else { "" },
            p.url
        ),
    }
}

async fn wait_for_preview(ctx: &Ctx<'_>, state: &FolderState) -> CliResult<PreviewView> {
    let until = Instant::now() + PREVIEW_WAIT;
    let wait = limits::PREVIEW_MAX_WAIT_SECS.min(ctx.client.timeout_secs().saturating_sub(5));
    loop {
        let asked = Instant::now();
        let p = ctx
            .client
            .preview(&state.app_id, Some(&state.commit), wait)
            .await?;
        if p.finished || p.commit != state.commit || Instant::now() >= until {
            return Ok(p);
        }
        // A server that answers at once is not asked in a tight loop.
        if asked.elapsed() < Duration::from_secs(1) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

fn preview_lines(p: &PreviewView) -> Vec<String> {
    let mut lines = vec![match p.state {
        PreviewState::Ready => format!("preview: {} (only the owner can open it)", p.url),
        PreviewState::Waiting => {
            "preview: not started yet. If that lasts, the part that runs previews may be down. The work is saved, and pushing again does not help".into()
        }
        PreviewState::Building => format!("preview: {} is still being prepared", p.url),
        PreviewState::Failed => "preview: FAILED, the app does not start".into(),
        PreviewState::Stopped => {
            "preview: stopped because nobody used it for a while; the next push starts it".into()
        }
    }];
    if let Some(message) = p.message.as_deref().filter(|m| !m.trim().is_empty()) {
        lines.push(indent(message));
    }
    if !p.checks.is_empty() {
        let words = p
            .checks
            .iter()
            .map(|c| {
                let state = match c.state {
                    PreviewCheckState::Running => "running",
                    PreviewCheckState::Passed => "ok",
                    PreviewCheckState::Failed => "FAILED",
                    PreviewCheckState::Skipped => "not run",
                };
                format!("{} {state}", c.name)
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("checks: {words}"));
    }
    for c in p
        .checks
        .iter()
        .filter(|c| c.state == PreviewCheckState::Failed)
    {
        lines.push(format!("{} failed:\n{}", c.name, indent(&c.detail)));
    }
    lines
}

fn indent(text: &str) -> String {
    text.trim_end()
        .lines()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------------------
// status, history, restore
// ---------------------------------------------------------------------------------------

/// What the folder says next to what the server says.
#[derive(Debug, Serialize)]
struct FolderView {
    path: PathBuf,
    changes: Vec<String>,
    conflicts: Vec<String>,
    behind: bool,
}

fn folder_view(s: &AppStatus, here: &Here) -> CliResult<FolderView> {
    let (root, state) = here;
    let now = state.collect(root)?;
    Ok(FolderView {
        path: root.clone(),
        changes: state.changes(&now),
        conflicts: state.unresolved(&now),
        behind: s.draft.commit != state.commit,
    })
}

pub async fn status(ctx: &Ctx<'_>, app: &AppArg) -> CliResult<ExitCode> {
    let t = target(ctx, app).await?;
    let s = ctx.client.app_status(&t.app).await?;
    let local = t.folder.as_ref().map(|h| folder_view(&s, h)).transpose()?;
    let mut lines = vec![s.summary.clone()];
    if let Some(p) = &s.preview {
        if p.commit == s.draft.commit {
            lines.extend(preview_lines(p));
        } else {
            lines.push(format!("preview: {} shows an older saved version", p.url));
        }
    }
    if let Ok(list) = ctx.client.access_list(&t.app).await {
        lines.extend(viewer_lines(&list, s.live.is_some()));
    }
    for c in &s.pending_confirmations {
        lines.push(format!(
            "waiting for a person to confirm: {} {}",
            c.summary, c.url
        ));
    }
    let next = match &local {
        Some(f) if !f.conflicts.is_empty() => {
            let e = settle_first(&f.conflicts);
            lines.push(e.message);
            e.hint.unwrap_or_default()
        }
        Some(f) if f.behind => {
            // A rollback saves the earlier version too, so its own words say what is newer.
            let what = match &s.draft.message {
                Some(message) => format!(": \u{201c}{message}\u{201d}"),
                None => ", from another computer or chat".into(),
            };
            lines.push(format!(
                "This app has newer saved work than this folder{what}."
            ));
            if !f.changes.is_empty() {
                lines.push(format!("not pushed yet: {}", say_paths(&f.changes)));
            }
            "run `agent-devbox pull` to bring it in; changes made here stay".into()
        }
        Some(f) if !f.changes.is_empty() => {
            lines.push(format!("not pushed yet: {}", say_paths(&f.changes)));
            "run `agent-devbox push`".into()
        }
        _ if s
            .preview
            .as_ref()
            .is_some_and(|p| p.commit == s.draft.commit && is_failed(p)) =>
        {
            "fix what failed, then run `agent-devbox push`".into()
        }
        Some(_) => {
            lines.push("Everything in this folder is saved.".into());
            s.next_action.clone()
        }
        None => s.next_action.clone(),
    };
    let mut data = json!(s);
    data["folder"] = json!(local);
    finish(ctx, data, lines, next)?;
    Ok(ExitCode::Ok)
}

pub async fn history(ctx: &Ctx<'_>, app: &AppArg) -> CliResult<ExitCode> {
    let t = target(ctx, app).await?;
    let h = ctx.client.app_history(&t.app).await?;
    let mut lines = vec!["Saved versions, newest first:".to_string()];
    for c in &h.checkpoints {
        let releases = match c.releases.as_slice() {
            [] => String::new(),
            some => format!(
                "  [release {}]",
                some.iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        lines.push(format!(
            "{}  {}  {}{releases}",
            short(&c.commit),
            c.saved_at.format("%Y-%m-%d %H:%M UTC"),
            c.message
        ));
    }
    let next =
        "to go back to one of these: agent-devbox restore <version>. Later versions are kept";
    finish(ctx, json!(h), lines, next.into())?;
    Ok(ExitCode::Ok)
}

/// Refuses to act on the saved version while the folder has work that is not in it.
fn all_pushed(s: &AppStatus, folder: Option<&Here>, what: &str) -> CliResult<()> {
    let Some(here) = folder else { return Ok(()) };
    let f = folder_view(s, here)?;
    if f.changes.is_empty() {
        return Ok(());
    }
    Err(CliError::with_hint(
        ErrorCode::Conflict,
        format!(
            "this folder has changes that are not pushed: {}",
            say_paths(&f.changes)
        ),
        format!(
            "Run `agent-devbox push` first and let the person look at the result, then {what}."
        ),
    ))
}

pub async fn restore(ctx: &Ctx<'_>, version: String, app: &AppArg) -> CliResult<ExitCode> {
    let t = target(ctx, app).await?;
    let s = ctx.client.app_status(&t.app).await?;
    all_pushed(&s, t.folder.as_ref(), "restore")?;
    let change = ops::app_restore(&t.app, version)?;
    let Some(done) = ctx.send(&change).await? else {
        return Ok(ExitCode::Ok);
    };
    let mut lines = vec![format!(
        "Went back to the version {}. It is now the newest saved version, and nothing was deleted.",
        short(&done.restored_from)
    )];
    if s.live.is_some() {
        lines.push("The published app has not changed. Publish again to change it.".into());
    }
    let Some((root, mut state)) = t.folder else {
        let next = "tell the person what they have again";
        finish(ctx, json!({ "restored": done }), lines, next.into())?;
        return Ok(ExitCode::Ok);
    };
    // Nothing in the folder was unpushed, so it can simply follow.
    let base = ctx
        .client
        .folder_source(&state.app_id, Some(&state.commit))
        .await?;
    let newest = ctx.client.folder_source(&state.app_id, None).await?;
    let merged = folder::merge(&root, &mut state, &base, &newest)?;
    lines.push("The files in this folder are that version too.".into());
    lines.extend(merged.notes);
    let shown = run_and_show(ctx, &root, &state, &mut lines).await?;
    let data = json!({
        "restored": done, "preview": shown.preview, "screenshot": shown.screenshot,
    });
    finish(ctx, data, lines, after_push(&shown))?;
    Ok(shown.exit_code())
}

// ---------------------------------------------------------------------------------------
// share, unshare, viewers
// ---------------------------------------------------------------------------------------

fn failed_build(r: &ReleaseView) -> Option<CliError> {
    let message = match (r.build, r.dev.observed) {
        (BuildStatus::Failed, _) => r.build_message.clone(),
        (_, ObservedState::Failed) => r.dev.message.clone(),
        _ => return None,
    };
    Some(CliError::with_hint(
        ErrorCode::RuntimeError,
        format!(
            "release {} could not be prepared: {}",
            r.number,
            message.unwrap_or_else(|| "no reason was given".into())
        ),
        "Fix the cause in the app's files, push, then try again.",
    ))
}

fn is_up(r: &ReleaseView) -> bool {
    r.dev.requested == RequestedState::Serve && r.dev.observed == ObservedState::Serving
}

/// The release made from the newest saved version, made now if there is none.
async fn release_of_draft(ctx: &Ctx<'_>, s: &AppStatus) -> CliResult<ReleaseView> {
    let same = s
        .reviews
        .iter()
        .find(|r| r.source_commit == s.draft.commit && failed_build(r).is_none());
    if let Some(r) = same {
        return Ok(r.clone());
    }
    let change = ops::release_create(&s.app.id, s.draft.commit.clone())?;
    change.send(ctx.client).await
}

/// Waits until people can open the review address of `r`, or it failed, or time is up.
async fn wait_until_up(ctx: &Ctx<'_>, r: ReleaseView) -> CliResult<ReleaseView> {
    let until = Instant::now() + RELEASE_WAIT;
    let mut r = r;
    loop {
        if let Some(failed) = failed_build(&r) {
            return Err(failed);
        }
        if is_up(&r) || Instant::now() >= until {
            return Ok(r);
        }
        tokio::time::sleep(RELEASE_POLL).await;
        r = ctx.client.release(&r.app_id, r.number).await?;
    }
}

pub struct Share {
    pub people: Vec<String>,
    pub app: AppArg,
    /// Show the newest saved version even though the app is published.
    pub review: bool,
}

pub async fn share(ctx: &Ctx<'_>, req: Share) -> CliResult<ExitCode> {
    let t = target(ctx, &req.app).await?;
    let s = ctx.client.app_status(&t.app).await?;
    let live = s.live.as_ref().filter(|_| !req.review);
    if ctx.dry_run {
        let what = if live.is_some() {
            "the published app"
        } else {
            "a review copy"
        };
        let text = format!("would ask to let {} open {what}", req.people.join(", "));
        return dry(ctx, "share", json!({ "people": req.people }), text);
    }
    let mut lines = Vec::new();
    let (release, url) = match live {
        Some(live) => {
            if s.draft.ahead_of_latest_release || s.draft.commit != live.source_commit {
                lines.push("Newer changes are saved but not published, so these people will not see them. To show those instead, add --review.".into());
            }
            (None, live.prod.url.clone())
        }
        None => {
            all_pushed(&s, t.folder.as_ref(), "share")?;
            let r = release_of_draft(ctx, &s).await?;
            (Some(r.number), r.dev.url.clone())
        }
    };
    let change = ops::access_change(&t.app, true, req.people.clone(), release)?;
    let answer = change.send(ctx.client).await?;
    let url = url.unwrap_or_default();
    let what = match release {
        Some(n) => format!(
            "a copy of the newest saved version (release {n}) for {} hours",
            limits::REVIEW_TTL_HOURS
        ),
        None => "the published app".into(),
    };
    let next = match &answer.pending {
        Some(pending) => {
            lines.push(format!(
                "{} can NOT open it yet. A person has to allow it first.",
                req.people.join(", ")
            ));
            lines.extend(confirmation_lines(pending));
            format!("give the person the confirmation link and say you cannot confirm it for them. After they confirm, {} can open {what} at {url}", req.people.join(", "))
        }
        None => format!("give them the link: {url}"),
    };
    let mut up = None;
    if let Some(number) = release {
        let r = ctx.client.release(&t.app, number).await?;
        let r = wait_until_up(ctx, r).await?;
        lines.push(if is_up(&r) {
            format!("The copy is ready at {url}")
        } else {
            format!("The copy at {url} is still being prepared. `agent-devbox status` says when it is ready.")
        });
        up = Some(is_up(&r));
    }
    let data =
        json!({ "app": s.app.slug, "url": url, "release": release, "ready": up, "access": answer });
    finish(ctx, data, lines, next)?;
    Ok(ExitCode::Ok)
}

pub async fn unshare(ctx: &Ctx<'_>, people: Vec<String>, app: &AppArg) -> CliResult<ExitCode> {
    let t = target(ctx, app).await?;
    let s = ctx.client.app_status(&t.app).await?;
    // Everywhere they are let in or may be about to be: the live app, and each review copy.
    let list = ctx.client.access_list(&t.app).await?;
    let mut scopes = std::collections::BTreeSet::from([None]);
    scopes.extend(s.reviews.iter().map(|r| Some(r.number)));
    scopes.extend(list.grants.iter().map(|g| match g.scope {
        AccessScope::Prod => None,
        AccessScope::Review { release } => Some(release),
    }));
    if ctx.dry_run {
        let text = format!(
            "would stop {} from opening {}",
            people.join(", "),
            s.app.slug
        );
        return dry(ctx, "unshare", json!({ "people": people }), text);
    }
    let mut lines = Vec::new();
    let mut answers = Vec::new();
    let mut removed = 0;
    for scope in scopes {
        let change = ops::access_change(&t.app, false, people.clone(), scope)?;
        let answer = change.send(ctx.client).await?;
        for g in &answer.removed {
            lines.push(format!(
                "{} can no longer open {}.",
                g.display_name,
                scope_words(&g.scope)
            ));
        }
        for waited in &answer.withdrawn {
            lines.push(format!(
                "This no longer waits to be confirmed, and its link does nothing: {waited}"
            ));
        }
        for still in answer.still_allowed_via.iter().filter(|w| w.allowed) {
            lines.push(format!(
                "BUT {} can still open {} through {}.",
                still.display_name,
                scope_words(&still.scope),
                still.via.join(", ")
            ));
        }
        removed += answer.removed.len() + answer.withdrawn.len();
        answers.push(answer);
    }
    if removed == 0 {
        lines.push(format!(
            "{} had no access of their own, so nothing changed.",
            people.join(", ")
        ));
    }
    let still = answers
        .iter()
        .any(|a| a.still_allowed_via.iter().any(|w| w.allowed));
    let next = if still {
        "tell the person that a group still lets them in, and ask whether to remove that group with `agent-devbox unshare <group>`"
    } else {
        "tell the person. A page that is already open stops within about two minutes"
    };
    finish(
        ctx,
        json!({ "app": s.app.slug, "changes": answers }),
        lines,
        next.into(),
    )?;
    Ok(ExitCode::Ok)
}

fn someone_sees_the_live_app(l: &AccessListResponse) -> bool {
    l.grants.iter().any(|g| g.scope == AccessScope::Prod)
}

/// Who can open what, besides the owner.
fn viewer_lines(l: &AccessListResponse, live: bool) -> Vec<String> {
    let only_the_owner = match (live, l.grants.is_empty()) {
        (true, _) if !someone_sees_the_live_app(l) => Some(
            "Only the owner can open the live app. `agent-devbox share <email>` lets others in.",
        ),
        (false, true) => Some("Nobody else can open it."),
        _ => None,
    };
    let grants = l.grants.iter().map(|g| {
        let until = g
            .expires_at
            .map(|at| format!(" until {}", minute(&at)))
            .unwrap_or_default();
        format!(
            "{} can open {}{until}.",
            g.display_name,
            scope_words(&g.scope)
        )
    });
    grants.chain(only_the_owner.map(String::from)).collect()
}

pub async fn viewers(ctx: &Ctx<'_>, app: &AppArg) -> CliResult<ExitCode> {
    let t = target(ctx, app).await?;
    let l = ctx.client.access_list(&t.app).await?;
    let s = ctx.client.app_status(&t.app).await?;
    let mut lines = vec![format!("{} owns it and can always open it.", l.owner_upn)];
    lines.extend(viewer_lines(&l, s.live.is_some()));
    let next =
        "agent-devbox share <email> adds someone; agent-devbox unshare <email> removes someone";
    finish(ctx, json!(l), lines, next.into())?;
    Ok(ExitCode::Ok)
}

// ---------------------------------------------------------------------------------------
// publish, rollback
// ---------------------------------------------------------------------------------------

pub async fn publish(ctx: &Ctx<'_>, app: &AppArg) -> CliResult<ExitCode> {
    let t = target(ctx, app).await?;
    let s = ctx.client.app_status(&t.app).await?;
    all_pushed(&s, t.folder.as_ref(), "publish")?;
    if let Some(live) = s
        .live
        .as_ref()
        .filter(|l| l.source_commit == s.draft.commit)
    {
        let lines = vec![format!(
            "The newest saved version is already published (release {}).",
            live.number
        )];
        let next = match &live.prod.url {
            Some(url) => format!("give the person the link: {url}"),
            None => "tell the person".into(),
        };
        finish(
            ctx,
            json!({ "app": s.app.slug, "release": live }),
            lines,
            next,
        )?;
        return Ok(ExitCode::Ok);
    }
    if ctx.dry_run {
        let text = format!(
            "would ask to publish the newest saved version of {}",
            s.app.slug
        );
        return dry(ctx, "publish", json!({ "commit": s.draft.commit }), text);
    }
    let r = wait_until_up(ctx, release_of_draft(ctx, &s).await?).await?;
    if !is_up(&r) {
        let lines = vec![format!(
            "Release {} is still being prepared. Nothing is published.",
            r.number
        )];
        let next = "run `agent-devbox publish` again in a minute; it goes on from here";
        finish(
            ctx,
            json!({ "app": s.app.slug, "release": r }),
            lines,
            next.into(),
        )?;
        return Ok(ExitCode::Timeout);
    }
    let asked = ops::release_request(&t.app, r.number)?
        .send(ctx.client)
        .await?;
    let mut lines = vec![format!(
        "It is NOT published yet. Release {} is ready, and a person has to confirm it.",
        r.number
    )];
    if let Some(url) = &r.dev.url {
        lines.push(format!(
            "The owner can look at exactly what will be published: {url}"
        ));
    }
    lines.extend(confirmation_lines(&asked));
    let mut next = "give the person the link and say you cannot confirm it for them. They may do it without telling you, so run `agent-devbox status` before you next say what is live".to_string();
    // Whoever could open a review copy does not follow the app when it goes live.
    let list = ctx.client.access_list(&t.app).await?;
    if !someone_sees_the_live_app(&list) {
        lines.push("Once it is live, only the owner can open it. The review copy is a separate link, and the people it was shared with are not let into the live app by it.".into());
        next.push_str(". Once it is live, run `agent-devbox share <email>` for each person who should use the live app: it asks for one more confirmation, and an approver's");
    }
    finish(
        ctx,
        json!({ "app": s.app.slug, "release": r, "confirm": asked }),
        lines,
        next,
    )?;
    Ok(ExitCode::Ok)
}

pub async fn rollback(ctx: &Ctx<'_>, app: &AppArg, to: Option<u32>) -> CliResult<ExitCode> {
    let t = target(ctx, app).await?;
    let change = ops::release_rollback(&t.app, to)?;
    let Some(asked) = ctx.send(&change).await? else {
        return Ok(ExitCode::Ok);
    };
    let mut lines =
        vec!["The published app has NOT changed yet. A person has to confirm it.".to_string()];
    lines.extend(confirmation_lines(&asked));
    let next = "give the person the link and say you cannot confirm it for them. The newer version stays saved. They may do it without telling you, so run `agent-devbox status` before you next say what is live".to_string();
    finish(ctx, json!({ "confirm": asked }), lines, next)?;
    Ok(ExitCode::Ok)
}

#[test]
fn a_preview_nothing_picks_up_is_not_called_nearly_ready() {
    let mut p: PreviewView = serde_json::from_value(json!({
        "commit": "a", "state": "waiting", "url": "https://x-preview.review.example.com/",
        "finished": false, "has_screenshot": false, "requested_at": "2026-12-20T09:00:00Z",
    }))
    .unwrap();
    let next = |p: &PreviewView| {
        after_push(&Shown {
            preview: Some(p.clone()),
            ..Shown::default()
        })
    };
    assert!(preview_lines(&p)[0].contains("not started yet"));
    assert!(next(&p).contains("their work is saved"));
    p.state = PreviewState::Building;
    assert!(preview_lines(&p)[0].ends_with("is still being prepared"));
    assert!(next(&p).contains("in a few seconds"));
}
