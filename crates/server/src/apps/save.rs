//! Saves and restores: crash-safe commits on the `draft` branch.
//!
//! Every commit an app gets goes through one operation row. Its inputs (parent, tree
//! digest, author, message, second-precision timestamp) are written before any source-host
//! call, so a retry rebuilds exactly the same commit. The commit ID is recorded before the
//! ref moves, so a process that dies after the ref moved leaves a row that the next save
//! or status completes. `draft` only ever moves by compare-and-swap from the recorded
//! parent: a different head is `save_parent_mismatch` and nothing moves.

use agent_devbox_protocol::{
    is_at_or_below, reasons, tree_digest, AppRestoreRequest, AppRestoreResponse, FrozenFile,
    RejectedFile, SaveRequest, SaveResponse, SaveStatus, SourceFile, DEPENDENCY_FILES,
    DRAFT_BRANCH,
};
use agent_devbox_source::validate::sha256_hex;
use agent_devbox_source::{
    validate_save, CommitFile, CommitSpec, RefAdvance, SavePolicy, SaveVerdict, Signature,
    TreeSource,
};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api_routes::ApiState;
use crate::apps::overview::{draft_view, release_overview};
use crate::apps::store::{op_kinds, AppRecord, DraftPointer, NewOperation, OperationRecord};
use crate::apps::{
    app_store_err, decode_json, error_from_json, error_to_json, now_seconds, source_err,
    validate_request_id, OperationState, REASON_REQUEST_ID_REUSED,
};
use crate::auth::CallerIdentity;
use crate::error::ApiError;
use crate::store::StoreError;

/// How far back `draft` history is searched for a commit a restore or a snapshot names.
pub const HISTORY_SCAN_LIMIT: usize = 2000;
const DEFAULT_SAVE_MESSAGE: &str = "Save checkpoint";
const MAX_MESSAGE_CHARS: usize = 500;

/// Points in a commit operation where a lab drill or a test can stop the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveStep {
    /// The operation row and its inputs are written. Nothing is on the host yet.
    OperationBegun,
    /// The commit exists on the host and its ID is on the row. `draft` has not moved.
    CommitCreated,
    /// `draft` points at the commit. The draft pointer and the row are not updated.
    RefAdvanced,
}

/// Returns true to stop the operation at that step, as if the process had died there.
pub type Failpoint<'a> = &'a (dyn Fn(SaveStep) -> bool + Send + Sync);

pub fn no_failpoint(_: SaveStep) -> bool {
    false
}

/// The lab crash drill: with `--dev-auth` and `ADB_FAILPOINT=save_after_ref_advance`, the
/// process exits with code 86 right after a save moved `draft`.
pub fn process_failpoint(state: &ApiState) -> impl Fn(SaveStep) -> bool + Send + Sync {
    let armed = state.dev_auth
        && std::env::var("ADB_FAILPOINT").is_ok_and(|v| v == "save_after_ref_advance");
    move |step| {
        if armed && step == SaveStep::RefAdvanced {
            tracing::error!("ADB_FAILPOINT=save_after_ref_advance: exiting after draft moved");
            std::process::exit(86);
        }
        false
    }
}

fn failpoint_hit(step: SaveStep) -> ApiError {
    ApiError::internal(format!("stopped by failpoint at {step:?}"))
}

/// Inputs of a save or restore, persisted before any source-host call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitOpInput {
    pub parent: String,
    pub tree_digest: String,
    pub author_name: String,
    pub author_email: String,
    pub message: String,
    pub timestamp: DateTime<Utc>,
    #[serde(default)]
    pub rejected: Vec<RejectedFile>,
    #[serde(default)]
    pub restored_from: Option<String>,
    /// Paths the client did not send. A retry rebuilds the tree with their kept versions
    /// from this list, so its digest matches the one persisted here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<RejectedFile>,
}

impl CommitOpInput {
    fn response(&self, commit: &str) -> SaveResponse {
        SaveResponse {
            status: if self.rejected.is_empty() {
                SaveStatus::Saved
            } else {
                SaveStatus::SavedPartial
            },
            commit: commit.to_string(),
            parent: self.parent.clone(),
            saved_at: self.timestamp,
            tree_digest: self.tree_digest.clone(),
            rejected: self.rejected.clone(),
        }
    }

    fn pointer(&self, commit: &str) -> DraftPointer {
        DraftPointer {
            commit: commit.to_string(),
            tree_digest: self.tree_digest.clone(),
            saved_at: self.timestamp,
            message: Some(self.message.clone()),
        }
    }
}

fn recorded_commit(op: &OperationRecord) -> Option<String> {
    op.progress
        .get("commit")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
}

fn parent_mismatch(expected: &str, actual: Option<&str>) -> ApiError {
    ApiError::conflict("a newer version was saved since these files were last read")
        .with_hint("Get the newer version, make the change again, then save.")
        .with_details(json!({
            "reason": reasons::SAVE_PARENT_MISMATCH,
            "expected_parent": expected,
            "actual": actual,
        }))
}

/// Canonical digest of a tree: SHA-256 per file, then [`tree_digest`].
pub fn digest_of_files(files: &[CommitFile]) -> String {
    let shas: Vec<String> = files.iter().map(|f| sha256_hex(&f.content)).collect();
    tree_digest(
        files
            .iter()
            .zip(&shas)
            .map(|(f, sha)| (f.path.as_str(), f.executable, sha.as_str())),
    )
}

/// Reads a whole commit from the host, sorted by path.
pub async fn read_commit_files(
    state: &ApiState,
    repo_id: u64,
    commit: &str,
) -> Result<Vec<CommitFile>, ApiError> {
    let tree = state
        .source
        .read_tree(repo_id, commit)
        .await
        .map_err(source_err)?;
    let mut files = Vec::with_capacity(tree.len());
    for entry in tree {
        let content = state
            .source
            .read_file(repo_id, commit, &entry.path)
            .await
            .map_err(source_err)?
            .ok_or_else(|| {
                ApiError::internal(format!("`{}` vanished from {commit}", entry.path))
            })?;
        files.push(CommitFile {
            path: entry.path,
            executable: entry.executable,
            content,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Fewest characters that may stand for a commit. The CLI shows twelve.
const SHORT_COMMIT_MIN: usize = 7;

/// The commit on the app's `draft` history that `version` names, whole or by its first
/// characters. None when there is none, or more than one.
pub async fn find_in_draft_history(
    state: &ApiState,
    app: &AppRecord,
    version: &str,
) -> Result<Option<String>, ApiError> {
    if version == app.draft.commit {
        return Ok(Some(version.to_string()));
    }
    let log = state
        .source
        .list_commits(app.repo_id, DRAFT_BRANCH, HISTORY_SCAN_LIMIT)
        .await
        .map_err(source_err)?;
    if version.len() < SHORT_COMMIT_MIN {
        return Ok(None);
    }
    let mut found = log.into_iter().filter(|c| c.id.starts_with(version));
    match (found.next(), found.next()) {
        (Some(only), None) => Ok(Some(only.id)),
        _ => Ok(None),
    }
}

/// Frozen files an app's saves must keep: from its template version when that version is
/// installed, otherwise the same paths as they are in the app's first commit.
pub async fn frozen_files_for_app(
    state: &ApiState,
    app: &AppRecord,
) -> Result<Vec<FrozenFile>, ApiError> {
    if let Some(template) = state.templates.get(&app.template, &app.template_version) {
        return Ok(template.frozen.clone());
    }
    let mut frozen = Vec::with_capacity(app.frozen_paths.len());
    for path in &app.frozen_paths {
        if let Some(bytes) = state
            .source
            .read_file(app.repo_id, &app.initial_commit, path)
            .await
            .map_err(source_err)?
        {
            frozen.push(FrozenFile {
                path: path.clone(),
                sha256: sha256_hex(&bytes),
            });
        }
    }
    Ok(frozen)
}

/// Paths the platform keeps: the template version's list, or the frozen paths recorded for
/// the app when that version is not installed.
pub fn managed_paths(state: &ApiState, app: &AppRecord) -> Vec<String> {
    match state.templates.get(&app.template, &app.template_version) {
        Some(template) => template.managed.clone(),
        None => app.frozen_paths.clone(),
    }
}

/// A package manifest or lockfile by name, in any folder.
pub fn is_dependency_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    DEPENDENCY_FILES.contains(&name.as_str())
}

/// Holds managed files at their saved version. One that was left out is put back, so a
/// folder without them saves cleanly. A changed one is refused by name, except a frozen
/// file, which `validate_save` answers by refusing the whole save.
async fn keep_managed_files(
    state: &ApiState,
    app: &AppRecord,
    parent: &str,
    frozen_paths: &[String],
    files: &mut Vec<CommitFile>,
    skipped: &[RejectedFile],
) -> Result<Vec<RejectedFile>, ApiError> {
    let managed = managed_paths(state, app);
    let mut refused = Vec::new();
    let saved = state
        .source
        .read_tree(app.repo_id, parent)
        .await
        .map_err(source_err)?;
    for entry in saved.iter().filter(|e| managed.contains(&e.path)) {
        if skipped.iter().any(|s| is_at_or_below(&entry.path, &s.path)) {
            continue;
        }
        let content = state
            .source
            .read_file(app.repo_id, parent, &entry.path)
            .await
            .map_err(source_err)?
            .ok_or_else(|| {
                ApiError::internal(format!("`{}` vanished from {parent}", entry.path))
            })?;
        match files.iter().position(|f| f.path == entry.path) {
            None => files.push(CommitFile {
                path: entry.path.clone(),
                executable: entry.executable,
                content,
            }),
            // Windows has no executable bit, so only the bytes count.
            Some(i) if files[i].content == content => files[i].executable = entry.executable,
            Some(_) if frozen_paths.contains(&entry.path) => {}
            Some(i) => {
                files.remove(i);
                refused.push(RejectedFile {
                    path: entry.path.clone(),
                    reason: reasons::FILE_MANAGED.into(),
                    detail: "the platform keeps this file; the change to it was not saved".into(),
                    line: None,
                });
            }
        }
    }
    files.retain(|f| {
        let own = managed.contains(&f.path) || saved.iter().any(|e| e.path == f.path);
        if own || !is_dependency_file(&f.path) {
            return true;
        }
        refused.push(RejectedFile {
            path: f.path.clone(),
            reason: reasons::FILE_DEPENDENCY.into(),
            detail: "packages are fixed by the template, so this file would do nothing".into(),
            line: None,
        });
        false
    });
    Ok(refused)
}

fn decode_files(files: &[SourceFile]) -> Result<Vec<CommitFile>, ApiError> {
    files
        .iter()
        .map(|f| {
            let content = base64::engine::general_purpose::STANDARD
                .decode(f.content_b64.as_bytes())
                .map_err(|e| {
                    ApiError::invalid_input(format!("`{}` is not valid base64: {e}", f.path))
                        .with_details(json!({ "reason": "invalid_input", "files": [f.path] }))
                })?;
            Ok(CommitFile {
                path: f.path.clone(),
                executable: f.executable,
                content,
            })
        })
        .collect()
}

fn refused(reason: &'static str, message: String, files: Vec<RejectedFile>) -> ApiError {
    // Both are about the project's state, not the request's shape: 409, like the CLI's
    // other "change the project first" answers.
    let err = if reason == reasons::SAVE_TOO_LARGE || reason == reasons::DEPENDENCIES_FROZEN {
        ApiError::conflict(message)
    } else {
        ApiError::invalid_input(message)
    };
    let err = if reason == reasons::DEPENDENCIES_FROZEN {
        err.with_hint(
            "Dependencies are fixed by the template version. Undo the change and use what the \
             template provides, or ask for a template upgrade.",
        )
    } else {
        err
    };
    err.with_details(json!({ "reason": reason, "files": files }))
}

/// `details.reason` when an app's template is not installed here and no frozen list was
/// recorded for it (an app rediscovered after a restore). Not in the protocol's `reasons`.
pub const TEMPLATE_UNKNOWN_REASON: &str = agent_devbox_protocol::reasons::TEMPLATE_UNKNOWN;

/// Without the template or a recorded frozen list nobody can tell which files are frozen,
/// so a save could change them unnoticed.
fn ensure_frozen_known(state: &ApiState, app: &AppRecord) -> Result<(), ApiError> {
    let installed = state
        .templates
        .get(&app.template, &app.template_version)
        .is_some();
    if installed || !app.frozen_paths.is_empty() {
        return Ok(());
    }
    Err(ApiError::conflict(format!(
        "template {} {} of `{}` is not installed, so its frozen files are unknown",
        app.template, app.template_version, app.slug
    ))
    .with_hint("Ask an administrator to install that template version before saving.")
    .with_details(json!({ "reason": TEMPLATE_UNKNOWN_REASON })))
}

/// Refuses a save that sends a path it also reports as not sent.
fn check_skipped(sent: &[SourceFile], skipped: &[RejectedFile]) -> Result<(), ApiError> {
    match skipped
        .iter()
        .find(|s| sent.iter().any(|f| is_at_or_below(&f.path, &s.path)))
    {
        Some(s) => Err(ApiError::invalid_input(format!(
            "`{}` is listed both as sent and as skipped",
            s.path
        ))),
        None => Ok(()),
    }
}

/// A frozen file is held to its template hash, never to the per-file size limit: it is
/// always sent, whatever its size. `validate_save` has already refused the save
/// unless every frozen file matches its hash, so one rejected only for its size is the
/// template's own content and is accepted.
fn accept_oversize_frozen(
    files: &[CommitFile],
    frozen_paths: &[String],
    accepted: &mut Vec<usize>,
    rejected: &mut Vec<RejectedFile>,
) {
    rejected.retain(|r| {
        if r.reason != reasons::FILE_TOO_LARGE || !frozen_paths.contains(&r.path) {
            return true;
        }
        match files.iter().position(|f| f.path == r.path) {
            Some(index) => {
                accepted.push(index);
                false
            }
            None => true,
        }
    });
}

/// Validates a full tree and builds what will be committed: every accepted file, plus,
/// for each refused or skipped path, its content in `parent` if it was there.
async fn build_save_tree(
    state: &ApiState,
    app: &AppRecord,
    parent: &str,
    mut files: Vec<CommitFile>,
    skipped: Vec<RejectedFile>,
) -> Result<(Vec<CommitFile>, Vec<RejectedFile>), ApiError> {
    let frozen = frozen_files_for_app(state, app).await?;
    // A frozen file too large to send cannot be checked, so it cannot be saved around.
    let frozen_skipped: Vec<RejectedFile> = skipped
        .iter()
        .filter(|s| frozen.iter().any(|f| f.path == s.path))
        .map(|s| RejectedFile {
            reason: reasons::FILE_FROZEN.to_string(),
            detail:
                "dependencies are fixed by the template version; this file is too large to check"
                    .into(),
            ..s.clone()
        })
        .collect();
    if !frozen_skipped.is_empty() {
        return Err(refused(
            reasons::DEPENDENCIES_FROZEN,
            "the save cannot include dependency files that the template version fixes".into(),
            frozen_skipped,
        ));
    }
    let frozen_paths: Vec<String> = frozen.iter().map(|f| f.path.clone()).collect();
    let kept = keep_managed_files(state, app, parent, &frozen_paths, &mut files, &skipped).await?;
    let (mut accepted, mut rejected) = match validate_save(&files, &SavePolicy::pilot(frozen)) {
        SaveVerdict::Refused {
            reason,
            message,
            files,
        } => return Err(refused(reason, message, files)),
        SaveVerdict::Accepted { accepted, rejected } => (accepted, rejected),
    };
    accept_oversize_frozen(&files, &frozen_paths, &mut accepted, &mut rejected);
    rejected.extend(kept);
    rejected.extend(skipped);
    let mut files: Vec<Option<CommitFile>> = files.into_iter().map(Some).collect();
    let mut tree: Vec<CommitFile> = accepted.iter().filter_map(|&i| files[i].take()).collect();
    // A refused path keeps its last saved version. Its new bytes never reach the host.
    if !rejected.is_empty() {
        let parent_tree = state
            .source
            .read_tree(app.repo_id, parent)
            .await
            .map_err(source_err)?;
        for entry in parent_tree {
            if !rejected
                .iter()
                .any(|r| is_at_or_below(&entry.path, &r.path))
                || tree.iter().any(|f| f.path == entry.path)
            {
                continue;
            }
            if let Some(content) = state
                .source
                .read_file(app.repo_id, parent, &entry.path)
                .await
                .map_err(source_err)?
            {
                tree.push(CommitFile {
                    path: entry.path,
                    executable: entry.executable,
                    content,
                });
            }
        }
    }
    tree.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((tree, rejected))
}

/// Steps 5 and 6 of a save, for any commit operation: create the commit from the
/// persisted row (unless its ID is already recorded), record the ID, advance `draft` from
/// the recorded parent without force, then move the draft pointer and finish the row in
/// one transaction.
pub async fn drive_commit_operation(
    state: &ApiState,
    app: &AppRecord,
    op: &OperationRecord,
    input: &CommitOpInput,
    tree: Option<TreeSource>,
    failpoint: Failpoint<'_>,
) -> Result<(AppRecord, SaveResponse), ApiError> {
    let commit = match recorded_commit(op) {
        Some(commit) => commit,
        None => {
            let tree = tree.ok_or_else(|| {
                ApiError::internal("a commit operation without a recorded commit needs its tree")
            })?;
            let spec = CommitSpec {
                parent: Some(input.parent.clone()),
                tree,
                author: Signature {
                    name: input.author_name.clone(),
                    email: input.author_email.clone(),
                },
                timestamp: input.timestamp,
                message: input.message.clone(),
            };
            let commit = state
                .source
                .create_commit(app.repo_id, &spec)
                .await
                .map_err(source_err)?;
            state
                .apps
                .record_operation_progress(&op.id, json!({ "commit": commit }))
                .await
                .map_err(app_store_err)?;
            if failpoint(SaveStep::CommitCreated) {
                return Err(failpoint_hit(SaveStep::CommitCreated));
            }
            commit
        }
    };
    match state
        .source
        .advance_ref(app.repo_id, DRAFT_BRANCH, Some(&input.parent), &commit)
        .await
        .map_err(source_err)?
    {
        RefAdvance::Advanced | RefAdvance::AlreadyAt => {}
        RefAdvance::NotFastForward => {
            return Err(ApiError::internal(format!(
                "commit {commit} does not descend from the draft it was made on"
            )))
        }
        RefAdvance::Conflict { actual } => {
            let err = parent_mismatch(&input.parent, actual.as_deref());
            let ended = state
                .apps
                .finish_operation(&op.id, OperationState::Failed, error_to_json(&err))
                .await
                .map_err(app_store_err)?;
            // A concurrent retry landed this commit and other work followed it.
            if let (OperationState::Done, Some(result)) = (ended.state, &ended.result) {
                return Ok((app.clone(), decode_json(result, "save result")?));
            }
            return Err(err);
        }
    }
    if failpoint(SaveStep::RefAdvanced) {
        return Err(failpoint_hit(SaveStep::RefAdvanced));
    }
    let response = input.response(&commit);
    let result = serde_json::to_value(&response).map_err(|e| ApiError::internal(e.to_string()))?;
    let updated = match state
        .apps
        .advance_draft(
            &app.id,
            &input.parent,
            input.pointer(&commit),
            Some((&op.id, result)),
        )
        .await
    {
        Ok(app) => app,
        Err(StoreError::Conflict(_)) => {
            let current = state.apps.get_app(&app.id).await.map_err(app_store_err)?;
            return Err(parent_mismatch(
                &input.parent,
                current.as_ref().map(|a| a.draft.commit.as_str()),
            ));
        }
        Err(err) => return Err(app_store_err(err)),
    };
    Ok((updated, response))
}

/// Completes operations that a crash left with their commit on `draft`, and fails those
/// that can never land. Runs before every save and status of the app.
pub async fn recover_app_operations(
    state: &ApiState,
    app: AppRecord,
) -> Result<AppRecord, ApiError> {
    let pending = state
        .apps
        .list_pending_operations(&app.id)
        .await
        .map_err(app_store_err)?;
    let mut app = app;
    let mut head: Option<Option<String>> = None;
    for op in pending {
        if op.kind != op_kinds::APP_SAVE && op.kind != op_kinds::APP_RESTORE {
            continue;
        }
        let Some(commit) = recorded_commit(&op) else {
            continue;
        };
        let Ok(input) = serde_json::from_value::<CommitOpInput>(op.input.clone()) else {
            continue;
        };
        let current = match &head {
            Some(h) => h.clone(),
            None => {
                let h = state
                    .source
                    .read_ref(app.repo_id, DRAFT_BRANCH)
                    .await
                    .map_err(source_err)?;
                head = Some(h.clone());
                h
            }
        };
        if current.as_deref() == Some(commit.as_str()) {
            let response = input.response(&commit);
            let result =
                serde_json::to_value(&response).map_err(|e| ApiError::internal(e.to_string()))?;
            match state
                .apps
                .advance_draft(
                    &app.id,
                    &input.parent,
                    input.pointer(&commit),
                    Some((&op.id, result)),
                )
                .await
            {
                Ok(updated) => {
                    tracing::info!(app_id = %app.id, commit = %commit, op = %op.id, "completed a save interrupted after its commit landed");
                    state
                        .record_audit(
                            &op.actor_id,
                            &app.owner_upn,
                            "app.save_recovered",
                            true,
                            json!({ "app_id": app.id, "commit": commit, "kind": op.kind, "request_id": op.request_id }),
                        )
                        .await;
                    app = updated;
                }
                Err(err) => {
                    tracing::warn!(app_id = %app.id, op = %op.id, error = %err, "could not complete an interrupted save");
                }
            }
        } else if current.as_deref() != Some(input.parent.as_str()) {
            // `draft` never moves back, so this operation's compare-and-swap can never succeed.
            let err = parent_mismatch(&input.parent, current.as_deref());
            state
                .apps
                .finish_operation(&op.id, OperationState::Failed, error_to_json(&err))
                .await
                .map_err(app_store_err)?;
        }
    }
    Ok(app)
}

fn save_message(raw: Option<&str>) -> String {
    let msg = raw.map(str::trim).filter(|m| !m.is_empty());
    match msg {
        Some(m) => m.chars().take(MAX_MESSAGE_CHARS).collect(),
        None => DEFAULT_SAVE_MESSAGE.to_string(),
    }
}

/// Saves the whole project tree as one commit on `draft`, as `caller`.
pub async fn save_app(
    state: &ApiState,
    caller: &CallerIdentity,
    app_id: &str,
    req: SaveRequest,
    failpoint: Failpoint<'_>,
) -> Result<SaveResponse, ApiError> {
    validate_request_id(&req.request_id)?;
    let _turn = crate::apps::io_lock::lock(app_id).await?;
    // Read once the lock is held, so the draft is the one the last save left.
    let app = state
        .apps
        .get_app(app_id)
        .await
        .map_err(app_store_err)?
        .ok_or_else(|| ApiError::not_found("app not found"))?;
    let app = recover_app_operations(state, app).await?;

    if let Some(op) = state
        .apps
        .get_operation(&caller.principal_id, op_kinds::APP_SAVE, &req.request_id)
        .await
        .map_err(app_store_err)?
    {
        return resume_save(state, &app, op, &req, failpoint).await;
    }

    // 1. Validate. A refused save changes nothing.
    ensure_frozen_known(state, &app)?;
    let files = decode_files(&req.files)?;
    check_skipped(&req.files, &req.skipped)?;
    let (tree, rejected) =
        build_save_tree(state, &app, &app.draft.commit, files, req.skipped.clone()).await?;
    // 2. The files must be based on the current draft.
    if req.expected_parent != app.draft.commit {
        return Err(parent_mismatch(
            &req.expected_parent,
            Some(&app.draft.commit),
        ));
    }
    // 3. Nothing to commit. With a refused or skipped file the folder still differs from the
    // draft, so the save is partial.
    let digest = digest_of_files(&tree);
    if digest == app.draft.tree_digest {
        return Ok(SaveResponse {
            status: if rejected.is_empty() {
                SaveStatus::Unchanged
            } else {
                SaveStatus::SavedPartial
            },
            commit: app.draft.commit.clone(),
            parent: app.draft.commit.clone(),
            saved_at: app.draft.saved_at,
            tree_digest: digest,
            rejected,
        });
    }
    // 4. Persist everything the commit depends on before touching the host.
    let input = CommitOpInput {
        parent: app.draft.commit.clone(),
        tree_digest: digest,
        author_name: caller.display_name.clone(),
        author_email: caller.upn.clone(),
        message: save_message(req.message.as_deref()),
        timestamp: now_seconds(),
        rejected,
        restored_from: None,
        skipped: req.skipped.clone(),
    };
    let (op, created) = state
        .apps
        .begin_operation(NewOperation {
            actor_id: caller.principal_id.clone(),
            kind: op_kinds::APP_SAVE.into(),
            request_id: req.request_id.clone(),
            app_id: Some(app.id.clone()),
            unique_key: None,
            input: serde_json::to_value(&input).map_err(|e| ApiError::internal(e.to_string()))?,
        })
        .await
        .map_err(app_store_err)?;
    if !created {
        return resume_save(state, &app, op, &req, failpoint).await;
    }
    if failpoint(SaveStep::OperationBegun) {
        return Err(failpoint_hit(SaveStep::OperationBegun));
    }
    // 5 and 6.
    let (_, response) = drive_commit_operation(
        state,
        &app,
        &op,
        &input,
        Some(TreeSource::Files(tree)),
        failpoint,
    )
    .await?;
    Ok(response)
}

/// A retry of a known request ID: every persisted value is reused, never recomputed.
async fn resume_save(
    state: &ApiState,
    app: &AppRecord,
    op: OperationRecord,
    req: &SaveRequest,
    failpoint: Failpoint<'_>,
) -> Result<SaveResponse, ApiError> {
    if op.app_id.as_deref() != Some(app.id.as_str()) {
        return Err(ApiError::invalid_input(
            "request_id was already used for a save of another app",
        )
        .with_details(json!({ "reason": REASON_REQUEST_ID_REUSED })));
    }
    match op.state {
        OperationState::Done => {
            let response: SaveResponse = decode_json(
                op.result.as_ref().unwrap_or(&serde_json::Value::Null),
                "save result",
            )?;
            return Ok(response);
        }
        OperationState::Failed => return Err(error_from_json(op.result.as_ref())),
        OperationState::Pending => {}
    }
    let input: CommitOpInput = decode_json(&op.input, "save input")?;
    let tree = if recorded_commit(&op).is_some() {
        None
    } else {
        // The commit was never created: rebuild the tree from this request's files and the
        // persisted skipped list. It must be the tree the row describes, or the retry would
        // make a different commit.
        let files = decode_files(&req.files)?;
        check_skipped(&req.files, &input.skipped)?;
        let (tree, _) =
            build_save_tree(state, app, &input.parent, files, input.skipped.clone()).await?;
        if digest_of_files(&tree) != input.tree_digest {
            return Err(ApiError::invalid_input(
                "request_id was already used for a save of a different project tree",
            )
            .with_hint("Save again with a new request_id.")
            .with_details(json!({ "reason": REASON_REQUEST_ID_REUSED })));
        }
        Some(TreeSource::Files(tree))
    };
    let (_, response) = drive_commit_operation(state, app, &op, &input, tree, failpoint).await?;
    Ok(response)
}

/// `POST /api/v1/apps/{app}/restore`: appends a commit whose tree is that of an earlier
/// draft commit. History is never rewritten.
pub async fn restore_app(
    state: &ApiState,
    caller: &CallerIdentity,
    app: AppRecord,
    req: AppRestoreRequest,
) -> Result<AppRestoreResponse, ApiError> {
    restore_app_with_message(state, caller, app, req, None).await
}

/// A restore whose checkpoint carries `message` instead of the default one.
pub async fn restore_app_with_message(
    state: &ApiState,
    caller: &CallerIdentity,
    app: AppRecord,
    req: AppRestoreRequest,
    message: Option<String>,
) -> Result<AppRestoreResponse, ApiError> {
    validate_request_id(&req.request_id)?;
    let app = recover_app_operations(state, app).await?;
    let op = match state
        .apps
        .get_operation(&caller.principal_id, op_kinds::APP_RESTORE, &req.request_id)
        .await
        .map_err(app_store_err)?
    {
        Some(op) => op,
        None => {
            let Some(commit) = find_in_draft_history(state, &app, req.commit.trim()).await? else {
                return Err(ApiError::invalid_input(format!(
                    "version `{}` is not in the saved history of `{}`",
                    req.commit, app.slug
                ))
                .with_hint("`agent-devbox history` lists the versions."));
            };
            let files = read_commit_files(state, app.repo_id, &commit).await?;
            let digest = digest_of_files(&files);
            if digest == app.draft.tree_digest {
                return restore_response(state, &app, &commit).await;
            }
            let short: String = commit.chars().take(12).collect();
            let input = CommitOpInput {
                parent: app.draft.commit.clone(),
                tree_digest: digest,
                author_name: caller.display_name.clone(),
                author_email: caller.upn.clone(),
                message: message.unwrap_or_else(|| format!("Restore checkpoint {short}")),
                timestamp: now_seconds(),
                rejected: Vec::new(),
                restored_from: Some(commit),
                skipped: Vec::new(),
            };
            let (op, _) = state
                .apps
                .begin_operation(NewOperation {
                    actor_id: caller.principal_id.clone(),
                    kind: op_kinds::APP_RESTORE.into(),
                    request_id: req.request_id.clone(),
                    app_id: Some(app.id.clone()),
                    unique_key: None,
                    input: serde_json::to_value(&input)
                        .map_err(|e| ApiError::internal(e.to_string()))?,
                })
                .await
                .map_err(app_store_err)?;
            op
        }
    };
    if op.app_id.as_deref() != Some(app.id.as_str()) {
        return Err(ApiError::invalid_input(
            "request_id was already used for a restore of another app",
        )
        .with_details(json!({ "reason": REASON_REQUEST_ID_REUSED })));
    }
    let input: CommitOpInput = decode_json(&op.input, "restore input")?;
    let restored_from = input
        .restored_from
        .clone()
        .ok_or_else(|| ApiError::internal("restore operation without a source commit"))?;
    let app = match op.state {
        OperationState::Failed => return Err(error_from_json(op.result.as_ref())),
        OperationState::Done => state
            .apps
            .get_app(&app.id)
            .await
            .map_err(app_store_err)?
            .unwrap_or(app),
        OperationState::Pending => {
            let tree = recorded_commit(&op)
                .is_none()
                .then(|| TreeSource::CopyOf(restored_from.clone()));
            let (updated, _) =
                drive_commit_operation(state, &app, &op, &input, tree, &no_failpoint).await?;
            state
                .record_audit(
                    &caller.principal_id,
                    &caller.upn,
                    "app.restore",
                    true,
                    json!({ "app_id": updated.id, "restored_from": restored_from, "commit": updated.draft.commit }),
                )
                .await;
            updated
        }
    };
    restore_response(state, &app, &restored_from).await
}

async fn restore_response(
    state: &ApiState,
    app: &AppRecord,
    restored_from: &str,
) -> Result<AppRestoreResponse, ApiError> {
    let overview = release_overview(state, app).await?;
    Ok(AppRestoreResponse {
        draft: draft_view(app, &overview),
        restored_from: restored_from.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> CommitFile {
        CommitFile {
            path: path.into(),
            executable: false,
            content: Vec::new(),
        }
    }

    fn too_large(path: &str) -> RejectedFile {
        RejectedFile {
            path: path.into(),
            reason: reasons::FILE_TOO_LARGE.into(),
            detail: String::new(),
            line: None,
        }
    }

    #[test]
    fn only_frozen_files_pass_the_size_limit() {
        let files = vec![file("app/main.py"), file("deps.lock"), file("data/big.csv")];
        let mut accepted = vec![0];
        let mut rejected = vec![
            too_large("deps.lock"),
            too_large("data/big.csv"),
            RejectedFile {
                reason: reasons::FILE_SECRET.into(),
                ..too_large("uv.lock")
            },
        ];
        accept_oversize_frozen(
            &files,
            &["deps.lock".to_string(), "uv.lock".to_string()],
            &mut accepted,
            &mut rejected,
        );
        assert_eq!(accepted, vec![0, 1]);
        let left: Vec<&str> = rejected.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(left, vec!["data/big.csv", "uv.lock"]);
    }
}
