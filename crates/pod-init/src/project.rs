//! The project on disk and its saved base: tree collection, hydration, sync, status and save.
//!
//! `base.json` in the state directory records the commit the disk was last hydrated from
//! or saved as, with the hash of every file. Status compares the disk with it and the base
//! with the saved draft; save sends the complete tree with that commit as the expected parent.
//!
//! `save.json` records the last save: the exact request while it has no answer, then the
//! answer. A retry with the same request ID resends that request byte for byte, or returns
//! that answer, so a save is applied at most once and never picks up later edits.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_devbox_protocol::{
    is_at_or_below, is_valid_project_path, limits, reasons, tree_digest, PodAppContext,
    RejectedFile, SaveRequest, SaveResponse, SaveStatus, SourceFile, SourceSnapshot, ToolError,
    ToolResult, PREVIEW_PORT,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::{DirEntry, WalkDir};

use crate::api::{name_list, ApiError, PodApi};
use crate::files::{is_ignored_dir, resolve_file_for_change};
use crate::process::child_env_from;
use crate::util::{
    internal, normalize_sha, reason, sha256_hex, tool_err, utf8_head, with_hint, write_atomic,
    TEMP_PREFIX,
};

pub const BASE_FILE: &str = "base.json";
pub const APP_CACHE_FILE: &str = "app.json";
/// The last save's request while it is unanswered, then its answer.
pub const SAVE_RECORD_FILE: &str = "save.json";
const LOCK_FILE: &str = "lock";
const LOCK_WAIT: Duration = Duration::from_secs(30);
/// Status lists at most this many changed paths.
pub const MAX_CHANGED_LISTED: usize = 50;
pub const DEFAULT_PREVIEW_WAIT: Duration = Duration::from_secs(60);
/// First word of the text line that tells a person the saved draft moved past this disk.
pub const BEHIND_PREFIX: &str = "behind:";
/// A save answer lists refused files up to this many bytes of JSON, then counts the rest,
/// so the answer stays well inside `limits::MAX_TOOL_TEXT_BYTES`.
const MAX_REJECTED_LIST_BYTES: usize = 32 * 1024;
/// Longest path or detail kept in one refused-file entry.
const MAX_REJECTED_FIELD_BYTES: usize = 300;
/// Largest files or busiest folders named when a whole save is refused as too large.
const MAX_NAMED_WHEN_TOO_LARGE: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseFile {
    pub sha256: String,
    pub executable: bool,
}

/// What the disk was last hydrated from or saved as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseState {
    pub commit: String,
    pub tree_digest: String,
    pub files: BTreeMap<String, BaseFile>,
}

impl BaseState {
    pub fn new(commit: String, files: BTreeMap<String, BaseFile>) -> Self {
        let tree_digest = tree_digest(
            files
                .iter()
                .map(|(path, f)| (path.as_str(), f.executable, f.sha256.as_str())),
        );
        Self {
            commit,
            tree_digest,
            files,
        }
    }
}

/// Everything the helper needs to act on one app workspace.
#[derive(Debug, Clone)]
pub struct AppWorkspace {
    pub project_root: PathBuf,
    pub state_dir: PathBuf,
    pub api: Option<PodApi>,
    /// Environment for project commands, already without the workspace token variables.
    pub child_env: Arc<Vec<(OsString, OsString)>>,
    /// How long a preview start waits for the health URL.
    pub preview_wait: Duration,
    /// Always `PREVIEW_PORT`; tests, which share a host, use a free one.
    pub(crate) preview_port: u16,
}

impl AppWorkspace {
    pub fn new(
        project_root: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        api: Option<PodApi>,
    ) -> Self {
        Self {
            project_root: project_root.into(),
            state_dir: state_dir.into(),
            api,
            child_env: Arc::new(child_env_from(std::env::vars_os())),
            preview_wait: DEFAULT_PREVIEW_WAIT,
            preview_port: PREVIEW_PORT,
        }
    }

    /// Replaces the environment project commands inherit. Token variables are still removed.
    pub fn with_child_env<I>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (OsString, OsString)>,
    {
        self.child_env = Arc::new(child_env_from(vars));
        self
    }

    pub(crate) fn api(&self) -> Result<&PodApi, ToolError> {
        self.api.as_ref().ok_or_else(|| {
            tool_err(
                reason::SETUP_REQUIRED,
                "the pod API URL is not configured, so the helper cannot reach the saved draft",
            )
        })
    }

    pub(crate) fn ensure_state_dir(&self) -> Result<(), ToolError> {
        fs::create_dir_all(&self.state_dir)
            .and_then(|()| fs::set_permissions(&self.state_dir, fs::Permissions::from_mode(0o700)))
            .map_err(|e| internal("cannot create the helper state directory", e))
    }

    pub(crate) fn state_path(&self, name: &str) -> PathBuf {
        self.state_dir.join(name)
    }

    pub fn load_base(&self) -> Result<Option<BaseState>, ToolError> {
        read_json(&self.state_path(BASE_FILE))
    }

    pub(crate) fn store_base(&self, base: &BaseState) -> Result<(), ToolError> {
        self.ensure_state_dir()?;
        write_json(&self.state_path(BASE_FILE), base)
    }

    pub(crate) fn cached_app(&self) -> Option<PodAppContext> {
        read_json(&self.state_path(APP_CACHE_FILE)).ok().flatten()
    }

    fn store_app(&self, ctx: &PodAppContext) {
        if self.ensure_state_dir().is_ok() {
            if let Err(e) = write_json(&self.state_path(APP_CACHE_FILE), ctx) {
                eprintln!("warning: {}", e.message);
            }
        }
    }

    /// The app this workspace belongs to, from the API and else from the last answer.
    pub async fn app_context(&self) -> Result<Option<PodAppContext>, ToolError> {
        let Some(api) = &self.api else {
            return Ok(self.cached_app());
        };
        match api.app_context().await {
            Ok(Some(ctx)) => {
                self.store_app(&ctx);
                Ok(Some(ctx))
            }
            Ok(None) => Ok(None),
            Err(err) => match self.cached_app() {
                Some(ctx) => Ok(Some(ctx)),
                None => Err(err.into_tool_error()),
            },
        }
    }

    /// The app ID without a network call when the helper has seen it before.
    pub async fn app_id(&self) -> String {
        if let Some(ctx) = self.cached_app() {
            return ctx.app_id;
        }
        self.app_context()
            .await
            .ok()
            .flatten()
            .map(|c| c.app_id)
            .unwrap_or_default()
    }

    /// Serializes hydrate, sync and save across helper processes (the tool server and a
    /// one-shot `workspace-ctl app` run by a command).
    pub(crate) async fn lock(&self) -> Result<StateLock, ToolError> {
        self.ensure_state_dir()?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.state_path(LOCK_FILE))
            .map_err(|e| internal("cannot open the helper lock", e))?;
        let deadline = tokio::time::Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(StateLock(file)),
                Err(fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(tool_err(
                        reason::TIMEOUT,
                        "another save, sync or hydrate is still running",
                    ))
                }
                Err(fs::TryLockError::Error(e)) => {
                    return Err(internal("cannot take the helper lock", e))
                }
            }
        }
    }

    /// The last save's record. A record that cannot be read is dropped with a warning: the
    /// next save is then built from the disk, as it was before records existed.
    fn load_save_record(&self) -> Option<SaveRecord> {
        match read_json(&self.state_path(SAVE_RECORD_FILE)) {
            Ok(record) => record,
            Err(err) => {
                eprintln!("warning: {}; the save record is ignored", err.message);
                self.clear_save_record();
                None
            }
        }
    }

    fn store_save_record(&self, record: &SaveRecordRef<'_>) -> Result<(), ToolError> {
        self.ensure_state_dir()?;
        write_json(&self.state_path(SAVE_RECORD_FILE), record)
    }

    fn clear_save_record(&self) {
        match fs::remove_file(self.state_path(SAVE_RECORD_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("warning: cannot remove the save record: {e}"),
        }
    }
}

/// Held for the duration of a hydrate, sync or save. Released on drop.
pub struct StateLock(#[allow(dead_code)] File);

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, ToolError> {
    match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| internal(&format!("{} is corrupt", path.display()), e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(internal(&format!("cannot read {}", path.display()), e)),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), ToolError> {
    let raw = serde_json::to_vec_pretty(value).map_err(|e| internal("cannot encode state", e))?;
    write_atomic(path, &raw, 0o600, true)
        .map_err(|e| internal(&format!("cannot write {}", path.display()), e))
}

async fn blocking<T, F>(f: F) -> Result<T, ToolError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ToolError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| internal("background task failed", e))?
}

// ---------------------------------------------------------------------------
// Tree
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub path: String,
    pub executable: bool,
    pub size: u64,
    pub sha256: String,
    /// Kept only when the scan was asked for content and the file fits the save limits.
    pub content: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct Scan {
    pub files: Vec<ScannedFile>,
    /// Entries that can never be saved (links, special files, invalid names), with why.
    pub skipped: Vec<(PathBuf, &'static str)>,
}

impl Scan {
    /// `tree_digest` of the disk. Entries that cannot be saved count too, so a disk that has
    /// any never looks equal to a saved draft.
    pub fn digest(&self) -> String {
        let skipped: Vec<_> = self
            .skipped
            .iter()
            .map(|(path, why)| (path.to_string_lossy(), *why))
            .collect();
        tree_digest(
            self.files
                .iter()
                .map(|f| (f.path.as_str(), f.executable, f.sha256.as_str()))
                .chain(skipped.iter().map(|(path, why)| (&**path, false, *why))),
        )
    }

    fn get(&self, path: &str) -> Option<&ScannedFile> {
        self.files
            .binary_search_by(|f| f.path.as_str().cmp(path))
            .ok()
            .map(|i| &self.files[i])
    }
}

fn hash_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), size))
}

/// Everything in the project but folders. Links are not followed, and ignored directories,
/// links in the place of one and the helper's temporary files are left out.
fn entries(root: &Path) -> impl Iterator<Item = walkdir::Result<DirEntry>> {
    WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            let ignored = is_ignored_dir(&name) && !entry.file_type().is_file();
            !ignored && !name.starts_with(TEMP_PREFIX)
        })
        .filter(|entry| !entry.as_ref().is_ok_and(|e| e.file_type().is_dir()))
}

/// Hashes every regular file of the project and notes what cannot be saved. With
/// `keep_content`, file bytes are kept while they fit the save limits.
pub fn scan_tree(root: &Path, keep_content: bool) -> io::Result<Scan> {
    let mut scan = Scan::default();
    if !root.exists() {
        return Ok(scan);
    }
    let mut kept_total = 0usize;
    for entry in entries(root) {
        let entry = entry.map_err(io::Error::other)?;
        let file_type = entry.file_type();
        let rel = entry.path().strip_prefix(root).map_err(io::Error::other)?;
        let valid = rel.to_str().filter(|r| is_valid_project_path(r));
        let (Some(path), true) = (valid, file_type.is_file()) else {
            let why = if file_type.is_symlink() {
                "symbolic links are not saved"
            } else if valid.is_none() {
                "not a valid project path"
            } else {
                "not a regular file"
            };
            scan.skipped.push((rel.to_path_buf(), why));
            continue;
        };
        let meta = entry.metadata().map_err(io::Error::other)?;
        let executable = meta.permissions().mode() & 0o100 != 0;
        let fits = keep_content
            && meta.len() <= limits::MAX_SAVE_FILE_BYTES as u64
            && kept_total + meta.len() as usize <= limits::MAX_SAVE_TOTAL_BYTES;
        let (sha256, size, content) = if fits {
            let bytes = fs::read(entry.path())?;
            kept_total += bytes.len();
            (sha256_hex(&bytes), bytes.len() as u64, Some(bytes))
        } else {
            let (sha, size) = hash_file(entry.path())?;
            (sha, size, None)
        };
        scan.files.push(ScannedFile {
            path: path.to_string(),
            executable,
            size,
            sha256,
            content,
        });
    }
    scan.files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(scan)
}

/// `tree_digest` of the project as it is on disk now.
pub fn project_tree_digest(root: &Path) -> io::Result<String> {
    scan_tree(root, false).map(|s| s.digest())
}

/// True when the project holds anything other than empty folders and ignored directories.
pub fn has_content(root: &Path) -> io::Result<bool> {
    if !root.exists() {
        return Ok(false);
    }
    match entries(root).next() {
        Some(entry) => entry.map(|_| true).map_err(io::Error::other),
        None => Ok(false),
    }
}

/// `A path`, `M path` and `D path` lines for the difference between the disk and the base,
/// sorted by path. Without a base every file is added. An entry that cannot be saved is
/// always a difference; it is listed with the reason, in place of the base files it hides.
pub fn changes(base: Option<&BaseState>, scan: &Scan) -> Vec<String> {
    let empty = BTreeMap::new();
    let base_files = base.map_or(&empty, |b| &b.files);
    let mut out: Vec<(String, char)> = Vec::new();
    let mut hidden: HashSet<&str> = HashSet::new();
    for (path, why) in &scan.skipped {
        let path = path.to_string_lossy();
        let before = hidden.len();
        hidden.extend(
            base_files
                .keys()
                .filter(|p| is_at_or_below(p, &path))
                .map(String::as_str),
        );
        let kind = if hidden.len() > before { 'M' } else { 'A' };
        out.push((format!("{path} ({why})"), kind));
    }
    for file in &scan.files {
        match base_files.get(&file.path) {
            None => out.push((file.path.clone(), 'A')),
            Some(b) if b.sha256 != file.sha256 || b.executable != file.executable => {
                out.push((file.path.clone(), 'M'))
            }
            Some(_) => {}
        }
    }
    for path in base_files.keys() {
        if scan.get(path).is_none() && !hidden.contains(path.as_str()) {
            out.push((path.clone(), 'D'));
        }
    }
    out.sort();
    out.into_iter()
        .map(|(path, kind)| format!("{kind} {path}"))
        .collect()
}

fn bounded_changes(mut changed: Vec<String>) -> Vec<String> {
    if changed.len() > MAX_CHANGED_LISTED {
        let more = changed.len() - MAX_CHANGED_LISTED;
        changed.truncate(MAX_CHANGED_LISTED);
        changed.push(format!("... and {more} more"));
    }
    changed
}

/// One sentence for a person when a status says the saved draft moved on, saying what to
/// do. `None` for any other result. The tool reply carries `behind` and `draft_commit`
/// instead; adapters word it themselves.
pub fn behind_note(status: &ToolResult) -> Option<String> {
    let ToolResult::Status {
        base_commit,
        dirty,
        behind: true,
        draft_commit,
        ..
    } = status
    else {
        return None;
    };
    let action = if *dirty {
        "This disk also has unsaved edits, so a save is refused until one side is chosen: \
         sync with force takes the saved draft and discards the edits listed above."
    } else {
        "This disk has no unsaved edits: run sync to take the saved draft before editing."
    };
    Some(format!(
        "{BEHIND_PREFIX} the saved draft is at {} and this disk is based on {base_commit}. {action}",
        draft_commit.as_deref().unwrap_or_default(),
    ))
}

/// `ToolResult::Status`: the disk against its base and, when the API answers, the base
/// against the saved draft (`behind`, `draft_commit`). `changed` holds at most fifty `A`, `M`
/// or `D` lines and then one `... and N more` line; `tree_digest` is the disk as it is now,
/// which is what a stop reports. A draft equal to what a save of this disk would make it
/// counts as the base: that save already happened, so the disk is not behind.
pub async fn status(ws: &AppWorkspace) -> Result<ToolResult, ToolError> {
    let mut base = ws.load_base()?;
    let root = ws.project_root.clone();
    let scan = blocking(move || {
        scan_tree(&root, false).map_err(|e| internal("cannot read the project", e))
    })
    .await?;
    let mut draft_commit = None;
    let mut behind = false;
    // Only a fresh answer counts: a cached one can be older than the base.
    if let (Some(api), Some(current)) = (&ws.api, base.clone()) {
        if let Ok(Some(ctx)) = api.app_context().await {
            ws.store_app(&ctx);
            if ctx.draft_commit != current.commit {
                match adoptable(&ctx, &current, &scan) {
                    Some((adopted, _)) => base = Some(adopted),
                    None => behind = true,
                }
            }
            draft_commit = Some(ctx.draft_commit);
        }
    }
    let changed = changes(base.as_ref(), &scan);
    Ok(ToolResult::Status {
        app_id: ws.app_id().await,
        base_commit: base.map(|b| b.commit).unwrap_or_default(),
        dirty: !changed.is_empty(),
        changed: bounded_changes(changed),
        tree_digest: scan.digest(),
        behind,
        draft_commit,
    })
}

fn frozen_paths(ctx: &PodAppContext) -> HashSet<&str> {
    ctx.frozen_files.iter().map(|f| f.path.as_str()).collect()
}

/// Splits the disk into the files a save sends and the entries it only names, with why:
/// links, special files, invalid names and files over the per-file limit. A frozen file is
/// always sent: the frozen check covers it, and the server exempts it from that limit.
fn split_scan(
    scan: Scan,
    frozen: &HashSet<&str>,
    max_file_bytes: u64,
) -> (Vec<ScannedFile>, Vec<RejectedFile>) {
    let unsaveable = |(path, why): (PathBuf, &str)| RejectedFile {
        path: path.to_string_lossy().into_owned(),
        reason: reasons::FILE_PATH_NOT_ALLOWED.to_string(),
        detail: why.to_string(),
        line: None,
    };
    let mut skipped: Vec<RejectedFile> = scan.skipped.into_iter().map(unsaveable).collect();
    let mut send = Vec::with_capacity(scan.files.len());
    for file in scan.files {
        if file.size > max_file_bytes && !frozen.contains(file.path.as_str()) {
            skipped.push(RejectedFile {
                detail: format!(
                    "{} bytes; a saved file holds at most {max_file_bytes} bytes, so the saved version is kept",
                    file.size
                ),
                path: file.path,
                reason: reasons::FILE_TOO_LARGE.to_string(),
                line: None,
            });
        } else {
            send.push(file);
        }
    }
    (send, skipped)
}

/// The draft after a save, as the server builds it: what was sent, except that a path left
/// out keeps what `parent` has at or below it.
fn tree_after_save(
    parent: &BTreeMap<String, BaseFile>,
    mut sent: BTreeMap<String, BaseFile>,
    left_out: &[RejectedFile],
) -> BTreeMap<String, BaseFile> {
    let is_left_out = |path: &str| left_out.iter().any(|r| is_at_or_below(path, &r.path));
    sent.retain(|path, _| !is_left_out(path));
    for (path, file) in parent.iter().filter(|(path, _)| is_left_out(path)) {
        sent.insert(path.clone(), file.clone());
    }
    sent
}

/// The base to record, with what a save would leave out, when the saved draft moved to
/// exactly what a save of this disk would make it (the server finished a save whose answer
/// was lost, or another chat saved the same files). `None` when it holds something else.
fn adoptable(
    ctx: &PodAppContext,
    base: &BaseState,
    scan: &Scan,
) -> Option<(BaseState, Vec<RejectedFile>)> {
    let limit = limits::MAX_SAVE_FILE_BYTES as u64;
    let (send, left_out) = split_scan(scan.clone(), &frozen_paths(ctx), limit);
    let sent = send
        .into_iter()
        .map(|file| {
            let saved = BaseFile {
                sha256: file.sha256,
                executable: file.executable,
            };
            (file.path, saved)
        })
        .collect();
    let view = BaseState::new(
        ctx.draft_commit.clone(),
        tree_after_save(&base.files, sent, &left_out),
    );
    (view.tree_digest == ctx.draft_tree_digest).then_some((view, left_out))
}

// ---------------------------------------------------------------------------
// Snapshots: hydrate and sync
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DecodedFile {
    path: String,
    executable: bool,
    sha256: String,
    content: Vec<u8>,
}

/// Checks a saved tree before any of it touches the disk.
fn decode_snapshot(snapshot: &SourceSnapshot) -> Result<Vec<DecodedFile>, ToolError> {
    let refuse = |message: String| tool_err(reason::INVALID_INPUT, message);
    let mut seen = HashSet::new();
    let mut files = Vec::with_capacity(snapshot.files.len());
    for file in &snapshot.files {
        if !is_valid_project_path(&file.path) {
            return Err(refuse(format!(
                "the saved draft contains a path that is not allowed: {:?}; nothing was written",
                file.path
            )));
        }
        if !seen.insert(file.path.as_str()) {
            return Err(refuse(format!(
                "the saved draft lists `{}` twice; nothing was written",
                file.path
            )));
        }
        let content = BASE64.decode(&file.content_b64).map_err(|e| {
            refuse(format!(
                "the saved draft has unreadable content for `{}`: {e}",
                file.path
            ))
        })?;
        files.push(DecodedFile {
            path: file.path.clone(),
            executable: file.executable,
            sha256: sha256_hex(&content),
            content,
        });
    }
    for file in &files {
        let mut prefix = file.path.as_str();
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            if seen.contains(parent) {
                return Err(refuse(format!(
                    "the saved draft has both a file `{parent}` and a file inside it; nothing was written"
                )));
            }
            prefix = parent;
        }
    }
    let digest = tree_digest(
        files
            .iter()
            .map(|f| (f.path.as_str(), f.executable, f.sha256.as_str())),
    );
    if digest != snapshot.tree_digest {
        return Err(tool_err(
            reason::INTERNAL,
            format!(
                "the saved draft {} does not match its tree digest ({} != {}); nothing was written",
                snapshot.commit, digest, snapshot.tree_digest
            ),
        ));
    }
    Ok(files)
}

fn file_mode(executable: bool) -> u32 {
    if executable {
        0o755
    } else {
        0o644
    }
}

fn write_project_file(root: &Path, file: &DecodedFile) -> Result<(), ToolError> {
    let resolved = resolve_file_for_change(root, &file.path)?;
    if let Some(parent) = resolved.abs.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| internal(&format!("cannot create the folder for `{}`", file.path), e))?;
    }
    write_atomic(
        &resolved.abs,
        &file.content,
        file_mode(file.executable),
        false,
    )
    .map_err(|e| internal(&format!("cannot write `{}`", file.path), e))
}

fn base_from_decoded(commit: &str, files: &[DecodedFile]) -> BaseState {
    BaseState::new(
        commit.to_string(),
        files
            .iter()
            .map(|f| {
                (
                    f.path.clone(),
                    BaseFile {
                        sha256: f.sha256.clone(),
                        executable: f.executable,
                    },
                )
            })
            .collect(),
    )
}

/// Removes now-empty folders above a deleted file, stopping at the project root.
fn prune_empty_parents(root: &Path, rel: &Path) {
    let mut current = rel.parent();
    while let Some(dir) = current.filter(|d| !d.as_os_str().is_empty()) {
        if fs::remove_dir(root.join(dir)).is_err() {
            break;
        }
        current = dir.parent();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HydrateOutcome {
    /// The project was empty and now holds the saved draft.
    Hydrated { commit: String, files: u32 },
    /// The project already had files; nothing was written.
    NotEmpty,
    /// The workspace has no app; nothing was written.
    NoApp,
}

/// Fills an empty project from the saved draft. Never overwrites a project that has files.
pub async fn hydrate(ws: &AppWorkspace) -> Result<HydrateOutcome, ToolError> {
    let api = ws.api()?;
    let Some(ctx) = api.app_context().await.map_err(|e| e.into_tool_error())? else {
        return Ok(HydrateOutcome::NoApp);
    };
    ws.store_app(&ctx);
    let _lock = ws.lock().await?;
    let root = ws.project_root.clone();
    let occupied = blocking(move || {
        fs::create_dir_all(&root).map_err(|e| internal("cannot create the project root", e))?;
        has_content(&root).map_err(|e| internal("cannot read the project", e))
    })
    .await?;
    if occupied {
        return Ok(HydrateOutcome::NotEmpty);
    }
    let snapshot = api.source().await.map_err(|e| e.into_tool_error())?;
    let files = decode_snapshot(&snapshot)?;
    let root = ws.project_root.clone();
    let files = blocking(move || {
        for file in &files {
            write_project_file(&root, file)?;
        }
        Ok(files)
    })
    .await?;
    ws.store_base(&base_from_decoded(&snapshot.commit, &files))?;
    // A record left from an earlier disk describes files this one never had.
    ws.clear_save_record();
    Ok(HydrateOutcome::Hydrated {
        commit: snapshot.commit,
        files: files.len() as u32,
    })
}

/// Replaces the project with the saved draft, leaving ignored directories alone.
/// Refused while the disk differs from its base unless `force`.
pub async fn sync(ws: &AppWorkspace, force: bool) -> Result<ToolResult, ToolError> {
    let api = ws.api()?;
    let _lock = ws.lock().await?;
    let base = ws.load_base()?;
    let root = ws.project_root.clone();
    let scan = blocking(move || {
        fs::create_dir_all(&root).map_err(|e| internal("cannot create the project root", e))?;
        scan_tree(&root, false).map_err(|e| internal("cannot read the project", e))
    })
    .await?;
    let changed = changes(base.as_ref(), &scan);
    if !changed.is_empty() && !force {
        return Err(with_hint(
            tool_err(
                reasons::WORKSPACE_DIRTY,
                format!(
                    "the project has edits that are not saved: {}",
                    name_list(&changed)
                ),
            ),
            "Save first, or sync with force to discard the edits on this disk.",
        ));
    }
    replace_with_draft(ws, api, scan).await
}

/// Makes the disk equal to the saved draft head: writes what differs, deletes everything
/// the draft does not have, leaves ignored directories alone and records the new base. The
/// caller holds the lock and has decided that the edits in `scan` may go. An unanswered
/// save is dropped with them: the disk no longer holds what it sent.
async fn replace_with_draft(
    ws: &AppWorkspace,
    api: &PodApi,
    scan: Scan,
) -> Result<ToolResult, ToolError> {
    let snapshot = api.source().await.map_err(|e| e.into_tool_error())?;
    let files = decode_snapshot(&snapshot)?;
    let root = ws.project_root.clone();
    let files = blocking(move || {
        let wanted: HashMap<&str, &DecodedFile> =
            files.iter().map(|f| (f.path.as_str(), f)).collect();
        // Links go first: a draft file may belong where one is now.
        let unsaveable = scan.skipped.iter().map(|(path, _)| path.as_path());
        let unwanted = scan
            .files
            .iter()
            .filter(|f| !wanted.contains_key(f.path.as_str()))
            .map(|f| Path::new(&f.path));
        for rel in unsaveable.chain(unwanted) {
            fs::remove_file(root.join(rel))
                .map_err(|e| internal(&format!("cannot delete `{}`", rel.display()), e))?;
            prune_empty_parents(&root, rel);
        }
        for file in &files {
            match scan.get(&file.path) {
                Some(disk) if disk.sha256 == file.sha256 && disk.executable == file.executable => {}
                Some(disk) if disk.sha256 == file.sha256 => {
                    fs::set_permissions(
                        root.join(&file.path),
                        fs::Permissions::from_mode(file_mode(file.executable)),
                    )
                    .map_err(|e| internal(&format!("cannot update `{}`", file.path), e))?;
                }
                _ => write_project_file(&root, file)?,
            }
        }
        Ok(files)
    })
    .await?;
    ws.store_base(&base_from_decoded(&snapshot.commit, &files))?;
    ws.clear_save_record();
    Ok(ToolResult::Synced {
        commit: snapshot.commit,
        files: files.len() as u32,
    })
}

// ---------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------

/// Frozen files that are missing or differ on disk, described for a message.
pub fn frozen_problems(ctx: &PodAppContext, scan: &Scan) -> Vec<String> {
    ctx.frozen_files
        .iter()
        .filter_map(|frozen| match scan.get(&frozen.path) {
            None => Some(format!("{} (deleted)", frozen.path)),
            Some(file) if file.sha256 != normalize_sha(&frozen.sha256) => {
                Some(format!("{} (changed)", frozen.path))
            }
            Some(_) => None,
        })
        .collect()
}

/// The limits a save is planned against. The helper uses [`SaveLimits::PILOT`], the
/// limits the server enforces.
#[derive(Debug, Clone, Copy)]
struct SaveLimits {
    files: usize,
    file_bytes: u64,
    total_bytes: u64,
}

impl SaveLimits {
    const PILOT: Self = Self {
        files: limits::MAX_SAVE_FILES,
        file_bytes: limits::MAX_SAVE_FILE_BYTES as u64,
        total_bytes: limits::MAX_SAVE_TOTAL_BYTES as u64,
    };
}

fn too_large(message: String, label: &str, names: &[String]) -> ToolError {
    with_hint(
        tool_err(
            reasons::SAVE_TOO_LARGE,
            format!("{message}. {label}: {}. Nothing was saved.", name_list(names)),
        ),
        "Delete or shrink the large files, or keep generated output in an ignored directory such as dist/.",
    )
}

/// The biggest files to send, largest first, for a message.
fn largest_files(files: &[ScannedFile]) -> Vec<String> {
    let mut sized: Vec<&ScannedFile> = files.iter().collect();
    sized.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    sized
        .into_iter()
        .take(MAX_NAMED_WHEN_TOO_LARGE)
        .map(|f| format!("{} ({} bytes)", f.path, f.size))
        .collect()
}

/// The top-level folders holding the most files to send, for a message.
fn busiest_folders(files: &[ScannedFile]) -> Vec<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for file in files {
        let folder = file
            .path
            .split_once('/')
            .map_or("(project root)", |(top, _)| top);
        *counts.entry(folder).or_default() += 1;
    }
    let mut counts: Vec<(&str, usize)> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    counts
        .into_iter()
        .take(MAX_NAMED_WHEN_TOO_LARGE)
        .map(|(folder, n)| {
            let folder = if folder == "(project root)" {
                folder.to_string()
            } else {
                format!("{folder}/")
            };
            format!("{folder} ({n} file{})", if n == 1 { "" } else { "s" })
        })
        .collect()
}

/// What a save of this disk sends and what it only names, unless a limit on the whole save,
/// counted over what is sent, refuses it.
fn plan_save(
    scan: Scan,
    frozen: &HashSet<&str>,
    limits: SaveLimits,
) -> Result<(Vec<ScannedFile>, Vec<RejectedFile>), ToolError> {
    let (send, skipped) = split_scan(scan, frozen, limits.file_bytes);
    if send.len() > limits.files {
        return Err(too_large(
            format!(
                "the project has {} files to save; a save holds at most {}",
                send.len(),
                limits.files
            ),
            "Folders with the most files",
            &busiest_folders(&send),
        ));
    }
    let total: u64 = send.iter().map(|f| f.size).sum();
    if total > limits.total_bytes {
        return Err(too_large(
            format!(
                "the files to save total {total} bytes; a save holds at most {}",
                limits.total_bytes
            ),
            "Largest files",
            &largest_files(&send),
        ));
    }
    Ok((send, skipped))
}

/// A save that went out, or is about to, with what applying its answer needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingSave {
    request: SaveRequest,
    /// The base the request was built on.
    parent: BaseState,
    /// Hash and mode of every file in `request.files`.
    sent: BTreeMap<String, BaseFile>,
}

/// `save.json` as read.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum SaveRecord {
    /// Sent with no answer yet. A retry with its request ID resends it as it is.
    Pending(Box<PendingSave>),
    /// Answered. A retry with its request ID gets this answer and sends nothing.
    Answered {
        request_id: String,
        result: Box<ToolResult>,
    },
}

/// `save.json` as written, without copying a request of up to 12 MiB.
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum SaveRecordRef<'a> {
    Pending(&'a PendingSave),
    Answered {
        request_id: &'a str,
        result: &'a ToolResult,
    },
}

/// Keeps a refused-file list inside the tool text bound: long paths and details are cut,
/// and past the byte budget one last entry, `... and N more`, counts what is not listed.
fn bound_rejected(rejected: Vec<RejectedFile>) -> Vec<RejectedFile> {
    let total = rejected.len();
    let mut out = Vec::with_capacity(total.min(64));
    let mut used = 0usize;
    for mut entry in rejected {
        if entry.path.len() > MAX_REJECTED_FIELD_BYTES {
            entry.path = format!("{}...", utf8_head(&entry.path, MAX_REJECTED_FIELD_BYTES));
        }
        if entry.detail.len() > MAX_REJECTED_FIELD_BYTES {
            entry.detail = format!("{}...", utf8_head(&entry.detail, MAX_REJECTED_FIELD_BYTES));
        }
        let size = serde_json::to_string(&entry).map_or(usize::MAX, |s| s.len() + 1);
        if used.saturating_add(size) > MAX_REJECTED_LIST_BYTES {
            break;
        }
        used += size;
        out.push(entry);
    }
    let more = total - out.len();
    if more > 0 {
        out.push(RejectedFile {
            path: format!("... and {more} more"),
            reason: "not_listed".to_string(),
            detail: format!(
                "{more} more files were not saved; status lists every path that differs from the saved draft"
            ),
            line: None,
        });
    }
    out
}

/// The base after a save's answer, and the answer as the caller sees it. A path left out
/// keeps its version in the parent, as the server keeps it, so the disk stays dirty for it.
fn apply_response(pending: PendingSave, mut response: SaveResponse) -> (BaseState, SaveResponse) {
    let next = BaseState::new(
        response.commit.clone(),
        tree_after_save(&pending.parent.files, pending.sent, &response.rejected),
    );
    if next.tree_digest != response.tree_digest {
        eprintln!(
            "warning: the saved draft digest {} differs from the helper's {}; status may report edits as saved",
            response.tree_digest, next.tree_digest
        );
    }
    response.rejected = bound_rejected(response.rejected);
    (next, response)
}

/// A save that got no answer. It may or may not have landed, so only the identical request
/// may go again.
fn unanswered(err: ApiError, request_id: &str) -> ToolError {
    let mut err = err.into_tool_error();
    err.message
        .push_str("; the save may or may not have reached the draft");
    with_hint(
        err,
        format!(
            "Retry the save with request_id {request_id}: the identical request is sent again, \
             so it is applied once. Edits made since then wait for the next save."
        ),
    )
}

/// The server stayed busy through every attempt. It did nothing, and the record stays so
/// the same request ID sends the same request.
fn still_busy(err: ApiError, request_id: &str) -> ToolError {
    let mut err = err.into_tool_error();
    err.message
        .push_str("; the save was tried a few times and nothing was saved");
    with_hint(
        err,
        format!(
            "Retry the save with request_id {request_id} in a moment: the same request is sent again."
        ),
    )
}

/// A refusal that holds until an administrator acts. The save is settled; say so plainly.
fn refused_for_now(mut err: ToolError) -> ToolError {
    let note = match err.reason.as_str() {
        reasons::TEMPLATE_UNKNOWN => {
            "Nothing was saved, and no save of this app can succeed until an administrator \
             installs its template version. The edits stay on this disk"
        }
        reasons::RESTORE_PENDING => {
            "Nothing was saved: saves resume once an administrator has reconciled the \
             restored service. The edits stay on this disk"
        }
        _ => return err,
    };
    err.message = format!("{}. {note}.", err.message.trim_end_matches('.'));
    err
}

/// Both the saved draft and this disk changed since the base.
fn diverged(base: &BaseState, draft: &str, edits: &[String]) -> ToolError {
    let count = edits.len();
    let noun = if count == 1 { "edit" } else { "edits" };
    with_hint(
        tool_err(
            reasons::SAVE_PARENT_MISMATCH,
            format!(
                "the saved draft moved to {draft} since this disk was based on {}, and this disk has {count} unsaved {noun} of its own. Nothing was saved.",
                base.commit
            ),
        ),
        format!(
            "Saving now would overwrite the newer draft. To take draft {draft}, run sync with \
             force: it discards these unsaved {noun}: {}. To keep them, read those files first, \
             sync with force, then make the {noun} again and save. If it is unclear which \
             version to keep, ask the owner.",
            name_list(edits)
        ),
    )
}

/// Saves the complete project as a draft checkpoint and moves the base to the new commit.
///
/// The answer is `ToolResult::Saved`, or `ToolResult::Synced` when this disk had no edits
/// and the saved draft had moved on: the disk then holds the newer draft.
pub async fn save(
    ws: &AppWorkspace,
    request_id: &str,
    message: Option<String>,
) -> Result<ToolResult, ToolError> {
    if request_id.trim().is_empty() || request_id.len() > 128 {
        return Err(tool_err(
            reason::INVALID_INPUT,
            "request_id must be 1 to 128 characters",
        ));
    }
    let api = ws.api()?;
    let _lock = ws.lock().await?;
    let Some(mut base) = ws.load_base()? else {
        return Err(with_hint(
            tool_err(
                reason::SETUP_REQUIRED,
                "this disk has no saved base: it was never filled from the saved draft",
            ),
            "Run sync (with force if the project already has files) to start from the saved draft.",
        ));
    };
    match ws.load_save_record() {
        Some(SaveRecord::Answered {
            request_id: answered,
            result,
        }) if answered == request_id => return Ok(*result),
        Some(SaveRecord::Pending(pending)) if pending.request.request_id == request_id => {
            // A retry: the identical request goes again, whatever the disk holds now.
            return send_save(ws, api, &base, *pending).await;
        }
        Some(SaveRecord::Pending(pending)) => {
            base = settle_unanswered(ws, api, base, *pending).await?;
        }
        _ => {}
    }
    let pending = prepare_save(ws, api, &base, request_id, message).await?;
    send_save(ws, api, &base, pending).await
}

/// Builds the request for the disk as it is: frozen files checked, what cannot be sent named
/// instead, the whole-save limits applied.
async fn prepare_save(
    ws: &AppWorkspace,
    api: &PodApi,
    base: &BaseState,
    request_id: &str,
    message: Option<String>,
) -> Result<PendingSave, ToolError> {
    let root = ws.project_root.clone();
    let scan = blocking(move || {
        scan_tree(&root, true).map_err(|e| internal("cannot read the project", e))
    })
    .await?;

    let ctx = api
        .app_context()
        .await
        .map_err(|e| e.into_tool_error())?
        .ok_or_else(|| {
            tool_err(
                reason::SETUP_REQUIRED,
                "this workspace has no app to save to",
            )
        })?;
    ws.store_app(&ctx);
    let frozen = frozen_problems(&ctx, &scan);
    if !frozen.is_empty() {
        return Err(with_hint(
            tool_err(
                reasons::DEPENDENCIES_FROZEN,
                format!(
                    "the project changes dependency files that the template version fixes: {}. Nothing was saved.",
                    name_list(&frozen)
                ),
            ),
            "Dependencies are fixed by the template version. Restore these files (undo the edit, or sync), then offer a supported alternative or a template upgrade request.",
        ));
    }
    let (send, skipped) = plan_save(scan, &frozen_paths(&ctx), SaveLimits::PILOT)?;

    let root = ws.project_root.clone();
    let (files, sent) = blocking(move || {
        let mut files = Vec::with_capacity(send.len());
        let mut sent = BTreeMap::new();
        for file in send {
            // Content the scan did not keep is read now, and hashed as read.
            let (content, sha256) = match file.content {
                Some(content) => (content, file.sha256),
                None => {
                    let content = fs::read(root.join(&file.path))
                        .map_err(|e| internal(&format!("cannot read `{}`", file.path), e))?;
                    let sha256 = sha256_hex(&content);
                    (content, sha256)
                }
            };
            sent.insert(
                file.path.clone(),
                BaseFile {
                    sha256,
                    executable: file.executable,
                },
            );
            files.push(SourceFile {
                path: file.path,
                executable: file.executable,
                content_b64: BASE64.encode(content),
            });
        }
        Ok((files, sent))
    })
    .await?;
    Ok(PendingSave {
        request: SaveRequest {
            request_id: request_id.to_string(),
            message,
            expected_parent: base.commit.clone(),
            files,
            skipped,
        },
        parent: base.clone(),
        sent,
    })
}

/// Records the request, sends it and applies the answer. Without an answer the record stays,
/// so a retry with the same request ID sends exactly this request again.
async fn send_save(
    ws: &AppWorkspace,
    api: &PodApi,
    base: &BaseState,
    pending: PendingSave,
) -> Result<ToolResult, ToolError> {
    let request_id = pending.request.request_id.clone();
    ws.store_save_record(&SaveRecordRef::Pending(&pending))?;
    let result = match api.save(&pending.request).await {
        Ok(response) => {
            let (next, response) = apply_response(pending, response);
            ws.store_base(&next)?;
            ToolResult::Saved(response)
        }
        Err(err) if err.is_busy() => return Err(still_busy(err, &request_id)),
        Err(err) if !err.is_definitive() => return Err(unanswered(err, &request_id)),
        Err(err) => {
            // The server refused it and changed nothing: the save is settled.
            ws.clear_save_record();
            let err = err.into_tool_error();
            if err.reason != reasons::SAVE_PARENT_MISMATCH {
                return Err(refused_for_now(err));
            }
            reconcile_mismatch(ws, api, base, err).await?
        }
    };
    let answered = SaveRecordRef::Answered {
        request_id: &request_id,
        result: &result,
    };
    if let Err(err) = ws.store_save_record(&answered) {
        eprintln!("warning: {}", err.message);
    }
    Ok(result)
}

/// An earlier save got no answer and this save has a new request ID. The earlier one goes
/// first, exactly as it was, so this save starts from the base its answer gives.
async fn settle_unanswered(
    ws: &AppWorkspace,
    api: &PodApi,
    base: BaseState,
    pending: PendingSave,
) -> Result<BaseState, ToolError> {
    match api.save(&pending.request).await {
        Ok(response) => {
            let (next, _) = apply_response(pending, response);
            ws.store_base(&next)?;
            ws.clear_save_record();
            Ok(next)
        }
        Err(err) if !err.is_definitive() => {
            let mut err = err.into_tool_error();
            err.message = format!(
                "an earlier save (request ID {}) is not settled yet: {}. Nothing new was sent",
                pending.request.request_id, err.message
            );
            Err(with_hint(
                err,
                "Retry in a moment. The earlier save is sent again first, exactly as it was, so neither is applied twice.",
            ))
        }
        Err(_) => {
            // Refused: it never landed and never will. This save goes from the same base.
            ws.clear_save_record();
            Ok(base)
        }
    }
}

/// `save_parent_mismatch`: the saved draft moved since this disk's base. What can be settled
/// without a person is: a draft equal to what this save would make becomes the base, and a
/// disk with no edits takes the newer draft. Only edits on both sides stay an error.
async fn reconcile_mismatch(
    ws: &AppWorkspace,
    api: &PodApi,
    base: &BaseState,
    err: ToolError,
) -> Result<ToolResult, ToolError> {
    let Ok(Some(ctx)) = api.app_context().await else {
        return Err(err);
    };
    ws.store_app(&ctx);
    if ctx.draft_commit == base.commit {
        // The draft is back at this base already; a new save goes through.
        return Err(err);
    }
    let root = ws.project_root.clone();
    let scan = blocking(move || {
        scan_tree(&root, false).map_err(|e| internal("cannot read the project", e))
    })
    .await?;
    if let Some((adopted, rejected)) = adoptable(&ctx, base, &scan) {
        ws.store_base(&adopted)?;
        // As the server answers a save with nothing new: `saved_partial` while files are
        // still not saved, `unchanged` otherwise. No commit is made either way.
        let status = if rejected.is_empty() {
            SaveStatus::Unchanged
        } else {
            SaveStatus::SavedPartial
        };
        return Ok(ToolResult::Saved(SaveResponse {
            status,
            commit: ctx.draft_commit.clone(),
            parent: ctx.draft_commit,
            saved_at: ctx.draft_saved_at.unwrap_or_else(Utc::now),
            tree_digest: ctx.draft_tree_digest,
            rejected: bound_rejected(rejected),
        }));
    }
    let edits = changes(Some(base), &scan);
    if edits.is_empty() {
        return replace_with_draft(ws, api, scan).await;
    }
    Err(diverged(base, &ctx.draft_commit, &edits))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use agent_devbox_protocol::{SaveStatus, ToolResult};

    use super::*;
    use crate::test_support::{
        app_context, snapshot, spawn_api, Fixture, MockApi, SaveMode, Shared, Stall,
    };

    const LOCK_V1: &[u8] = b"lockfile v1\n";
    const APP_V1: &[u8] = b"export const App = () => null;\r\n";

    /// The starter draft with this README.
    fn draft_with(commit: &str, readme: &[u8]) -> SourceSnapshot {
        snapshot(
            commit,
            &[
                ("README.md", readme, false),
                ("frontend/src/App.tsx", APP_V1, false),
                ("frontend/pnpm-lock.yaml", LOCK_V1, false),
                ("scripts/dev.sh", b"#!/bin/sh\necho dev\n", true),
            ],
        )
    }

    fn draft() -> SourceSnapshot {
        draft_with("c1", b"# Bond tracker\n")
    }

    async fn app_fixture() -> (Fixture, Shared) {
        let draft = draft();
        let ctx = app_context(&draft, &[("frontend/pnpm-lock.yaml", LOCK_V1)]);
        let state = MockApi::new(Some(ctx), draft);
        let url = spawn_api(state.clone()).await;
        (Fixture::new(Some(&url)), state)
    }

    /// A hydrated fixture whose saves stop waiting for an answer after 1.5 s. Answered saves
    /// take milliseconds; the margin is for a loaded host.
    async fn impatient_fixture() -> (Fixture, Shared) {
        let (mut fx, state) = app_fixture().await;
        fx.ws.api = fx
            .ws
            .api
            .take()
            .map(|api| api.with_save_timeout(Duration::from_millis(1500)));
        hydrate(&fx.ws).await.unwrap();
        (fx, state)
    }

    fn oversize(extra: usize) -> Vec<u8> {
        vec![b'x'; limits::MAX_SAVE_FILE_BYTES + extra]
    }

    async fn saved(fx: &Fixture, request_id: &str, message: Option<&str>) -> SaveResponse {
        match save(&fx.ws, request_id, message.map(str::to_string)).await {
            Ok(ToolResult::Saved(response)) => response,
            other => panic!("{other:?}"),
        }
    }

    fn refused(entries: &[RejectedFile]) -> Vec<(&str, &str)> {
        entries
            .iter()
            .map(|r| (r.path.as_str(), r.reason.as_str()))
            .collect()
    }

    async fn status_of(fx: &Fixture) -> (bool, Vec<String>, String, String) {
        match status(&fx.ws).await.unwrap() {
            ToolResult::Status {
                dirty,
                changed,
                tree_digest,
                base_commit,
                ..
            } => (dirty, changed, tree_digest, base_commit),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn hydrate_fills_an_empty_project_and_status_is_clean() {
        let (fx, _state) = app_fixture().await;
        // Ignored directories do not make a project occupied.
        fx.write("node_modules/left/index.js", b"x");
        std::os::unix::fs::symlink("node_modules", fx.path("dist")).unwrap();
        let outcome = hydrate(&fx.ws).await.unwrap();
        assert_eq!(
            outcome,
            HydrateOutcome::Hydrated {
                commit: "c1".into(),
                files: 4
            }
        );
        assert_eq!(
            fx.read("frontend/src/App.tsx"),
            b"export const App = () => null;\r\n"
        );
        let mode = fs::metadata(fx.path("scripts/dev.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        let base = fx.ws.load_base().unwrap().unwrap();
        assert_eq!(base.commit, "c1");
        assert_eq!(base.tree_digest, draft().tree_digest);

        let (dirty, changed, digest, base_commit) = status_of(&fx).await;
        assert!(!dirty, "{changed:?}");
        assert_eq!(digest, draft().tree_digest);
        assert_eq!(base_commit, "c1");
        assert_eq!(project_tree_digest(fx.root()).unwrap(), draft().tree_digest);
    }

    #[tokio::test]
    async fn hydrate_never_overwrites_a_project_with_files() {
        let (fx, _state) = app_fixture().await;
        fx.write("README.md", b"mine\n");
        assert_eq!(hydrate(&fx.ws).await.unwrap(), HydrateOutcome::NotEmpty);
        assert_eq!(fx.read("README.md"), b"mine\n");
        assert!(fx.ws.load_base().unwrap().is_none());
    }

    #[tokio::test]
    async fn hydrate_without_an_app_leaves_the_workspace_alone() {
        let state = MockApi::new(None, draft());
        let url = spawn_api(state).await;
        let fx = Fixture::new(Some(&url));
        assert_eq!(hydrate(&fx.ws).await.unwrap(), HydrateOutcome::NoApp);
        assert_eq!(fs::read_dir(fx.root()).unwrap().count(), 0);
        assert!(!fx.ws.state_dir.join(BASE_FILE).exists());
    }

    #[tokio::test]
    async fn hydrate_refuses_a_snapshot_with_an_escaping_path() {
        let (fx, state) = app_fixture().await;
        {
            let mut api = state.lock().unwrap();
            let mut evil = snapshot("c9", &[("ok.txt", b"fine", false)]);
            evil.files.push(agent_devbox_protocol::SourceFile {
                path: "../escape.txt".into(),
                executable: false,
                content_b64: BASE64.encode(b"pwned"),
            });
            api.draft = evil;
        }
        let err = hydrate(&fx.ws).await.unwrap_err();
        assert_eq!(err.reason, "invalid_input");
        assert!(err.message.contains("../escape.txt"));
        assert!(!fx.tmp.path().join("escape.txt").exists());
        assert!(!fx.path("ok.txt").exists());
        assert!(fx.ws.load_base().unwrap().is_none());
    }

    #[tokio::test]
    async fn status_reports_added_modified_and_deleted_but_never_ignored_dirs() {
        let (fx, _state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("README.md", b"# Changed\n");
        fx.write("frontend/src/new.ts", b"export {};\n");
        fs::remove_file(fx.path("scripts/dev.sh")).unwrap();
        fx.write("frontend/node_modules/pkg/index.js", b"ignored");
        fx.write("dist/index.html", b"ignored");
        fx.write("backend/__pycache__/x.pyc", b"ignored");
        std::os::unix::fs::symlink("/etc/hostname", fx.path("link")).unwrap();

        let (dirty, changed, digest, _) = status_of(&fx).await;
        assert!(dirty);
        assert_eq!(
            changed,
            [
                "M README.md",
                "A frontend/src/new.ts",
                "A link (symbolic links are not saved)",
                "D scripts/dev.sh"
            ]
        );
        assert_ne!(digest, draft().tree_digest);
    }

    #[tokio::test]
    async fn status_bounds_the_changed_list() {
        let (fx, _state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        for i in 0..60 {
            fx.write(&format!("gen/f{i:02}.txt"), b"x");
        }
        let (_, changed, _, _) = status_of(&fx).await;
        assert_eq!(changed.len(), MAX_CHANGED_LISTED + 1);
        assert_eq!(changed.last().unwrap(), "... and 10 more");
    }

    #[tokio::test]
    async fn save_sends_the_full_tree_and_moves_the_base() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("README.md", b"# Bond tracker v2\n");
        fx.write("frontend/node_modules/pkg/index.js", b"ignored");
        let resp = saved(&fx, "req-1", Some("update readme")).await;
        assert_eq!(resp.status, SaveStatus::Saved);
        assert_eq!(resp.commit, "c2");
        {
            let api = state.lock().unwrap();
            let sent = &api.saves[0];
            assert_eq!(sent.expected_parent, "c1");
            assert_eq!(sent.request_id, "req-1");
            assert_eq!(sent.message.as_deref(), Some("update readme"));
            let paths: Vec<&str> = sent.files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(
                paths,
                [
                    "README.md",
                    "frontend/pnpm-lock.yaml",
                    "frontend/src/App.tsx",
                    "scripts/dev.sh"
                ]
            );
            assert!(sent.files[3].executable);
        }
        let (dirty, changed, digest, base_commit) = status_of(&fx).await;
        assert!(!dirty, "{changed:?}");
        assert_eq!(base_commit, "c2");
        assert_eq!(digest, resp.tree_digest);

        // The next save is based on the new commit.
        fx.write("README.md", b"# v3\n");
        let resp = saved(&fx, "req-2", None).await;
        assert_eq!(resp.parent, "c2");
        assert_eq!(state.lock().unwrap().saves[1].expected_parent, "c2");
    }

    #[tokio::test]
    async fn saved_partial_keeps_the_rejected_file_dirty() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        state.lock().unwrap().save_mode = SaveMode::Reject(vec!["README.md".into()]);
        fx.write("README.md", b"api_key = AKIA...\n");
        fx.write("notes.txt", b"new file\n");
        let resp = saved(&fx, "req-1", None).await;
        assert_eq!(resp.status, SaveStatus::SavedPartial);
        assert_eq!(resp.rejected[0].path, "README.md");
        let (dirty, changed, _, base_commit) = status_of(&fx).await;
        assert_eq!(base_commit, resp.commit);
        assert!(dirty);
        assert_eq!(changed, ["M README.md"]);
    }

    #[tokio::test]
    async fn a_changed_frozen_file_fails_locally_without_upload() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("frontend/pnpm-lock.yaml", b"lockfile v2 with left-pad\n");
        let err = save(&fx.ws, "req-1", None).await.unwrap_err();
        assert_eq!(err.reason, reasons::DEPENDENCIES_FROZEN);
        assert!(err.message.contains("frontend/pnpm-lock.yaml (changed)"));
        assert!(err.hint.is_some());
        fs::remove_file(fx.path("frontend/pnpm-lock.yaml")).unwrap();
        let err = save(&fx.ws, "req-1", None).await.unwrap_err();
        assert!(err.message.contains("frontend/pnpm-lock.yaml (deleted)"));
        assert!(state.lock().unwrap().saves.is_empty());
        assert_eq!(fx.ws.load_base().unwrap().unwrap().commit, "c1");
    }

    #[tokio::test]
    async fn server_refusals_keep_their_reason_and_files() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("README.md", b"changed\n");

        state.lock().unwrap().save_mode = SaveMode::Frozen(vec!["backend/uv.lock".into()]);
        let err = save(&fx.ws, "req-1", None).await.unwrap_err();
        assert_eq!(err.reason, reasons::DEPENDENCIES_FROZEN);
        assert!(err
            .message
            .contains("backend/uv.lock (this file was changed)"));

        // Another chat saved: the draft moved past this disk's base.
        {
            let mut api = state.lock().unwrap();
            api.save_mode = SaveMode::Accept;
            api.draft = draft_with("c7", b"# theirs\n");
        }
        let err = save(&fx.ws, "req-2", None).await.unwrap_err();
        assert_eq!(err.reason, reasons::SAVE_PARENT_MISMATCH);
        assert!(err.hint.is_some());
        assert_eq!(fx.ws.load_base().unwrap().unwrap().commit, "c1");
    }

    // -- Item: an oversize file is named and the rest is saved ------------------------

    #[tokio::test]
    async fn an_oversize_file_is_named_and_the_rest_is_saved() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("README.md", b"# Bond tracker v2\n");
        fx.write("data/big.json", &oversize(1));
        // A saved file that grew too large keeps its saved version.
        fx.write("frontend/src/App.tsx", &oversize(10));

        let resp = saved(&fx, "req-1", None).await;
        assert_eq!(resp.status, SaveStatus::SavedPartial);
        assert_eq!(
            refused(&resp.rejected),
            [
                ("data/big.json", reasons::FILE_TOO_LARGE),
                ("frontend/src/App.tsx", reasons::FILE_TOO_LARGE)
            ]
        );
        {
            let api = state.lock().unwrap();
            let sent = &api.saves[0];
            let paths: Vec<&str> = sent.files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(
                paths,
                ["README.md", "frontend/pnpm-lock.yaml", "scripts/dev.sh"]
            );
            assert_eq!(refused(&sent.skipped), refused(&resp.rejected));
            // The new README is saved; the saved App.tsx stays; big.json never arrives.
            let expected = draft_with("c2", b"# Bond tracker v2\n");
            assert_eq!(api.draft.commit, "c2");
            assert_eq!(api.draft.tree_digest, expected.tree_digest);
        }
        let base = fx.ws.load_base().unwrap().unwrap();
        assert_eq!(base.commit, resp.commit);
        assert_eq!(base.tree_digest, resp.tree_digest);

        // The base is the new commit, but the disk is not the draft: it stays dirty, and the
        // digest a stop reports is the disk's own.
        let (dirty, changed, digest, base_commit) = status_of(&fx).await;
        assert_eq!(base_commit, "c2");
        assert!(dirty);
        assert_eq!(changed, ["A data/big.json", "M frontend/src/App.tsx"]);
        assert_eq!(digest, project_tree_digest(fx.root()).unwrap());
        assert_ne!(digest, resp.tree_digest);

        // Saving again with nothing new: the server names the skipped files again as a
        // partial save without a commit, and the base stays.
        let again = saved(&fx, "req-2", None).await;
        assert_eq!(again.status, SaveStatus::SavedPartial);
        assert_eq!((again.commit.as_str(), again.parent.as_str()), ("c2", "c2"));
        assert_eq!(refused(&again.rejected).len(), 2);
        assert_eq!(state.lock().unwrap().draft.commit, "c2");
        assert_eq!(fx.ws.load_base().unwrap().unwrap(), base);
    }

    #[tokio::test]
    async fn what_cannot_be_saved_is_reported_and_keeps_its_saved_version() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::symlink;

        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        // A saved file and a saved folder are replaced by links; a new name is not UTF-8.
        fs::remove_file(fx.path("README.md")).unwrap();
        symlink("scripts/dev.sh", fx.path("README.md")).unwrap();
        fs::rename(fx.path("frontend/src"), fx.tmp.path().join("src")).unwrap();
        symlink(fx.tmp.path().join("src"), fx.path("frontend/src")).unwrap();
        let odd = fx.root().join(OsString::from_vec(b"caf\xe9.txt".to_vec()));
        fs::write(&odd, b"x").unwrap();
        fx.write("notes.txt", b"new\n");
        let left_out = [
            "M README.md (symbolic links are not saved)",
            "A caf\u{fffd}.txt (not a valid project path)",
            "M frontend/src (symbolic links are not saved)",
        ];

        let (dirty, changed, digest, _) = status_of(&fx).await;
        assert!(dirty);
        assert_eq!(changed[..3], left_out);
        assert_eq!(changed[3..], ["A notes.txt"]);

        let resp = saved(&fx, "req-1", None).await;
        assert_eq!(resp.status, SaveStatus::SavedPartial);
        let not_allowed = reasons::FILE_PATH_NOT_ALLOWED;
        assert_eq!(
            refused(&resp.rejected),
            [
                ("README.md", not_allowed),
                ("caf\u{fffd}.txt", not_allowed),
                ("frontend/src", not_allowed)
            ]
        );
        let paths = |api: &MockApi| -> Vec<String> {
            api.draft.files.iter().map(|f| f.path.clone()).collect()
        };
        assert_eq!(
            paths(&state.lock().unwrap()),
            [
                "README.md",
                "frontend/pnpm-lock.yaml",
                "frontend/src/App.tsx",
                "notes.txt",
                "scripts/dev.sh"
            ]
        );

        // The new file is saved, the disk still is not, and a stop cannot take it for saved.
        let (dirty, changed, after, base_commit) = status_of(&fx).await;
        assert_eq!((dirty, base_commit.as_str()), (true, "c2"));
        assert_eq!(changed, left_out);
        assert_eq!(after, digest);
        assert_ne!(after, resp.tree_digest);

        // Without the entries nothing is unsaved; sync with force removes them.
        sync(&fx.ws, false).await.unwrap_err();
        sync(&fx.ws, true).await.unwrap();
        assert!(!odd.exists());
        assert_eq!(fx.read("README.md"), b"# Bond tracker\n");
        assert_eq!(fx.read("frontend/src/App.tsx"), APP_V1);
        assert!(!fs::symlink_metadata(fx.path("frontend/src"))
            .unwrap()
            .is_symlink());
        let (dirty, _, digest, _) = status_of(&fx).await;
        assert_eq!((dirty, &digest), (false, &resp.tree_digest));

        // One extra link is enough for the server to see a disk that is not saved.
        symlink("README.md", fx.path("extra")).unwrap();
        let (dirty, _, digest, _) = status_of(&fx).await;
        assert!(dirty && digest != resp.tree_digest);
    }

    // -- Server refusals: busy, and refused until an administrator acts ---------------

    /// A hydrated fixture that waits only briefly between `app_busy` answers.
    async fn quick_busy_fixture() -> (Fixture, Shared) {
        let (mut fx, state) = app_fixture().await;
        fx.ws.api = fx
            .ws
            .api
            .take()
            .map(|api| api.with_busy_waits(&[Duration::from_millis(20); 2]));
        hydrate(&fx.ws).await.unwrap();
        (fx, state)
    }

    #[tokio::test]
    async fn a_busy_app_gets_the_same_request_again_a_few_times() {
        let (fx, state) = quick_busy_fixture().await;
        fx.write("README.md", b"# v2\n");
        state.lock().unwrap().busy = 2;
        let resp = saved(&fx, "req-1", None).await;
        assert_eq!(resp.commit, "c2");
        {
            let api = state.lock().unwrap();
            assert_eq!(api.saves.len(), 3);
            assert!(api.saves.iter().all(|s| s == &api.saves[0]));
        }

        // Still busy after every attempt: reported, and the record stays for the same ID.
        fx.write("README.md", b"# v3\n");
        state.lock().unwrap().busy = 5;
        let err = save(&fx.ws, "req-2", None).await.unwrap_err();
        assert_eq!(err.reason, reasons::APP_BUSY);
        assert!(err.message.contains("nothing was saved"), "{}", err.message);
        assert!(err.hint.as_deref().unwrap().contains("req-2"), "{err:?}");
        fx.write("README.md", b"# v4, after the refusal\n");
        state.lock().unwrap().busy = 0;
        let resp = saved(&fx, "req-2", None).await;
        let api = state.lock().unwrap();
        assert_eq!(api.saves.len(), 7);
        assert!(api.saves[3..].iter().all(|s| s == &api.saves[3]));
        assert_eq!(resp.parent, "c2");
        let readme = api.draft.files.iter().find(|f| f.path == "README.md");
        assert_eq!(readme.unwrap().content_b64, BASE64.encode(b"# v3\n"));
    }

    #[tokio::test]
    async fn a_refusal_until_an_administrator_acts_settles_the_save() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("README.md", b"# v2\n");
        state.lock().unwrap().save_mode = SaveMode::Refuse(reasons::TEMPLATE_UNKNOWN);
        let err = save(&fx.ws, "req-1", None).await.unwrap_err();
        assert_eq!(err.reason, reasons::TEMPLATE_UNKNOWN);
        assert!(
            err.message.contains("Nothing was saved")
                && err.message.contains("until an administrator installs"),
            "{}",
            err.message
        );
        assert!(err.hint.is_some());
        assert!(!fx.ws.state_path(SAVE_RECORD_FILE).exists(), "settled");

        state.lock().unwrap().save_mode = SaveMode::Refuse(reasons::RESTORE_PENDING);
        let err = save(&fx.ws, "req-2", None).await.unwrap_err();
        assert_eq!(err.reason, reasons::RESTORE_PENDING);
        assert!(err.message.contains("Nothing was saved"), "{}", err.message);

        // Once fixed, a new save is built from the disk; the refused ones are not resent.
        state.lock().unwrap().save_mode = SaveMode::Accept;
        fx.write("README.md", b"# v3\n");
        saved(&fx, "req-3", None).await;
        let ids: Vec<String> = state
            .lock()
            .unwrap()
            .saves
            .iter()
            .map(|s| s.request_id.clone())
            .collect();
        assert_eq!(ids, ["req-1", "req-2", "req-3"]);
    }

    #[tokio::test]
    async fn an_oversize_frozen_file_is_still_a_frozen_refusal() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("frontend/pnpm-lock.yaml", &oversize(1));
        let err = save(&fx.ws, "req-1", None).await.unwrap_err();
        assert_eq!(err.reason, reasons::DEPENDENCIES_FROZEN);
        assert!(err.message.contains("frontend/pnpm-lock.yaml (changed)"));
        assert!(state.lock().unwrap().saves.is_empty());
    }

    fn scanned(path: &str, size: u64) -> ScannedFile {
        ScannedFile {
            path: path.into(),
            executable: false,
            size,
            sha256: String::new(),
            content: None,
        }
    }

    #[test]
    fn whole_save_refusals_count_what_is_sent_and_name_the_largest() {
        let limits = SaveLimits {
            files: 4,
            file_bytes: 100,
            total_bytes: 250,
        };
        let none = HashSet::new();
        let scan = |files: Vec<ScannedFile>| Scan {
            files,
            skipped: Vec::new(),
        };

        // An oversize file is skipped and counts toward neither limit.
        let (send, skipped) = plan_save(
            scan(vec![
                scanned("a.txt", 90),
                scanned("b.bin", 5000),
                scanned("c.txt", 90),
                scanned("d.txt", 60),
            ]),
            &none,
            limits,
        )
        .unwrap();
        assert_eq!(send.len(), 3);
        assert_eq!(refused(&skipped), [("b.bin", reasons::FILE_TOO_LARGE)]);

        // Over the total after skipping: refused, naming the largest files sent.
        let err = plan_save(
            scan(vec![
                scanned("a.txt", 90),
                scanned("b.bin", 5000),
                scanned("big/x.json", 100),
                scanned("big/y.json", 95),
            ]),
            &none,
            limits,
        )
        .unwrap_err();
        assert_eq!(err.reason, reasons::SAVE_TOO_LARGE);
        assert!(err.message.contains("total 285 bytes"), "{}", err.message);
        assert!(
            err.message.contains(
                "Largest files: big/x.json (100 bytes); big/y.json (95 bytes); a.txt (90 bytes). Nothing was saved."
            ),
            "{}",
            err.message
        );
        assert!(!err.message.contains("b.bin"));
        assert!(err.hint.is_some());

        // Too many files: refused, naming the folders that hold them.
        let many: Vec<ScannedFile> = ["gen/1", "gen/2", "gen/3", "gen/4", "src/a", "x.md"]
            .iter()
            .map(|p| scanned(p, 1))
            .collect();
        let err = plan_save(scan(many), &none, limits).unwrap_err();
        assert_eq!(err.reason, reasons::SAVE_TOO_LARGE);
        assert!(
            err.message.contains(
                "has 6 files to save; a save holds at most 4. Folders with the most files: gen/ (4 files); (project root) (1 file); src/ (1 file)"
            ),
            "{}",
            err.message
        );

        // A frozen file is never skipped, whatever its size.
        let frozen: HashSet<&str> = ["b.bin"].into_iter().collect();
        let roomy = SaveLimits {
            total_bytes: 10_000,
            ..limits
        };
        let (send, skipped) =
            plan_save(scan(vec![scanned("b.bin", 5000)]), &frozen, roomy).unwrap();
        assert!(skipped.is_empty());
        assert_eq!(send.len(), 1);
    }

    #[test]
    fn refused_file_lists_stay_within_the_tool_text_bound() {
        let many: Vec<RejectedFile> = (0..2000)
            .map(|i| RejectedFile {
                path: format!("gen/{i:04}/{}", "p".repeat(200)),
                reason: reasons::FILE_TOO_LARGE.into(),
                detail: "d".repeat(2000),
                line: None,
            })
            .collect();
        let bounded = bound_rejected(many);
        let json = serde_json::to_string(&bounded).unwrap();
        assert!(json.len() < limits::MAX_TOOL_TEXT_BYTES, "{}", json.len());
        let (last, listed) = bounded.split_last().unwrap();
        assert!(listed.len() > 20);
        assert_eq!(last.path, format!("... and {} more", 2000 - listed.len()));
        for entry in listed {
            assert_eq!(entry.reason, reasons::FILE_TOO_LARGE);
            assert!(entry.path.starts_with("gen/"));
            assert!(entry.detail.len() <= MAX_REJECTED_FIELD_BYTES + 3);
        }
        let few = listed[..2].to_vec();
        assert_eq!(bound_rejected(few.clone()), few);
    }

    // -- Item: a retry resends the identical request ------------------------------------

    #[tokio::test]
    async fn a_retry_after_a_lost_answer_resends_the_identical_request() {
        let (fx, state) = impatient_fixture().await;
        fx.write("README.md", b"# first\n");
        fx.write("data/big.json", &oversize(1));
        state.lock().unwrap().stall = Some(Stall::AfterCommit);
        let err = save(&fx.ws, "req-1", Some("first".into()))
            .await
            .unwrap_err();
        assert_eq!(err.reason, "internal");
        assert!(err.hint.as_deref().unwrap().contains("req-1"), "{err:?}");
        assert_eq!(fx.ws.load_base().unwrap().unwrap().commit, "c1");

        // The agent keeps editing, then retries with the same request ID.
        fx.write("README.md", b"# second\n");
        fx.write("notes.txt", b"later\n");
        let resp = saved(&fx, "req-1", Some("another message")).await;
        {
            let api = state.lock().unwrap();
            assert_eq!(api.saves.len(), 2);
            assert_eq!(api.saves[1], api.saves[0], "the retry is the same request");
            assert_eq!(api.saves[1].message.as_deref(), Some("first"));
            assert_eq!(api.saves[1].skipped.len(), 1);
        }
        assert_eq!(resp.commit, "c2");
        assert_eq!(
            refused(&resp.rejected),
            [("data/big.json", reasons::FILE_TOO_LARGE)]
        );
        // Only what the first attempt sent is saved; the later edits are not.
        let (dirty, changed, _, base_commit) = status_of(&fx).await;
        assert_eq!(base_commit, "c2");
        assert!(dirty);
        assert_eq!(changed, ["M README.md", "A data/big.json", "A notes.txt"]);

        // A retry after the answer arrived gets that answer and sends nothing.
        let again = save(&fx.ws, "req-1", None).await.unwrap();
        assert_eq!(again, ToolResult::Saved(resp));
        assert_eq!(state.lock().unwrap().saves.len(), 2);
        assert_eq!(fx.ws.load_base().unwrap().unwrap().commit, "c2");
    }

    #[tokio::test]
    async fn a_new_save_first_settles_an_unanswered_one() {
        let (fx, state) = impatient_fixture().await;
        fx.write("README.md", b"# first\n");
        state.lock().unwrap().stall = Some(Stall::AfterCommit);
        save(&fx.ws, "req-1", None).await.unwrap_err();

        fx.write("notes.txt", b"later\n");
        let resp = saved(&fx, "req-2", None).await;
        {
            let api = state.lock().unwrap();
            let sent: Vec<(&str, &str)> = api
                .saves
                .iter()
                .map(|s| (s.request_id.as_str(), s.expected_parent.as_str()))
                .collect();
            assert_eq!(sent, [("req-1", "c1"), ("req-1", "c1"), ("req-2", "c2")]);
            assert_eq!(api.saves[1], api.saves[0]);
        }
        assert_eq!((resp.parent.as_str(), resp.commit.as_str()), ("c2", "c3"));
        let (dirty, _, _, base_commit) = status_of(&fx).await;
        assert!(!dirty);
        assert_eq!(base_commit, "c3");
    }

    #[tokio::test]
    async fn sync_drops_an_unanswered_save() {
        let (fx, state) = impatient_fixture().await;
        fx.write("README.md", b"# abandoned\n");
        state.lock().unwrap().stall = Some(Stall::BeforeCommit);
        save(&fx.ws, "req-1", None).await.unwrap_err();
        sync(&fx.ws, true).await.unwrap();
        assert_eq!(fx.read("README.md"), b"# Bond tracker\n");

        fx.write("notes.txt", b"new\n");
        saved(&fx, "req-2", None).await;
        let api = state.lock().unwrap();
        let ids: Vec<&str> = api.saves.iter().map(|s| s.request_id.as_str()).collect();
        assert_eq!(
            ids,
            ["req-1", "req-2"],
            "the abandoned save is not sent again"
        );
        let readme = api.draft.files.iter().find(|f| f.path == "README.md");
        assert_eq!(
            readme.unwrap().content_b64,
            BASE64.encode(b"# Bond tracker\n")
        );
    }

    // -- Item: adopt the head when the disk already equals it --------------------------

    #[tokio::test]
    async fn a_mismatch_against_a_draft_equal_to_the_disk_adopts_it() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("README.md", b"# v2\n");
        fx.write("data/big.json", &oversize(1));
        // The server finished an earlier save by itself: the draft holds what this save
        // would make it.
        let head = draft_with("c9", b"# v2\n");
        let saved_at = "2026-12-01T09:30:00Z".parse().unwrap();
        {
            let mut api = state.lock().unwrap();
            api.draft = head.clone();
            api.app.as_mut().unwrap().draft_saved_at = Some(saved_at);
        }

        // No new commit; partial because big.json is still not saved, as the server says it.
        let resp = saved(&fx, "req-new", None).await;
        assert_eq!(resp.status, SaveStatus::SavedPartial);
        assert_eq!((resp.commit.as_str(), resp.parent.as_str()), ("c9", "c9"));
        assert_eq!(resp.tree_digest, head.tree_digest);
        assert_eq!(resp.saved_at, saved_at);
        assert_eq!(
            refused(&resp.rejected),
            [("data/big.json", reasons::FILE_TOO_LARGE)]
        );
        assert_eq!(state.lock().unwrap().saves.len(), 1, "no second request");

        let (dirty, changed, _, base_commit) = status_of(&fx).await;
        assert_eq!(base_commit, "c9");
        assert!(dirty);
        assert_eq!(changed, ["A data/big.json"]);
        // The next save goes from the adopted head.
        fx.write("README.md", b"# v3\n");
        let resp = saved(&fx, "req-next", None).await;
        assert_eq!(resp.parent, "c9");
    }

    #[tokio::test]
    async fn a_mismatch_with_no_local_edits_takes_the_newer_draft() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        let newer = snapshot(
            "c5",
            &[
                ("README.md", b"# Restored\n", false),
                ("frontend/src/App.tsx", APP_V1, false),
                ("frontend/pnpm-lock.yaml", LOCK_V1, false),
                ("backend/main.py", b"print('hi')\n", false),
            ],
        );
        state.lock().unwrap().draft = newer.clone();

        let result = save(&fx.ws, "req-1", None).await.unwrap();
        assert_eq!(
            result,
            ToolResult::Synced {
                commit: "c5".into(),
                files: 4
            }
        );
        assert_eq!(fx.read("README.md"), b"# Restored\n");
        assert!(!fx.path("scripts/dev.sh").exists());
        assert_eq!(state.lock().unwrap().saves.len(), 1);
        let (dirty, _, digest, base_commit) = status_of(&fx).await;
        assert!(!dirty);
        assert_eq!(base_commit, "c5");
        assert_eq!(digest, newer.tree_digest);
    }

    #[tokio::test]
    async fn a_mismatch_with_edits_on_both_sides_says_what_sync_discards() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("README.md", b"# mine\n");
        fx.write("notes.txt", b"mine\n");
        state.lock().unwrap().draft = draft_with("c7", b"# theirs\n");

        let err = save(&fx.ws, "req-1", None).await.unwrap_err();
        assert_eq!(err.reason, reasons::SAVE_PARENT_MISMATCH);
        assert!(
            err.message
                .contains("moved to c7 since this disk was based on c1")
                && err.message.contains("2 unsaved edits"),
            "{}",
            err.message
        );
        let hint = err.hint.unwrap();
        assert!(hint.contains("run sync with force"), "{hint}");
        assert!(
            hint.contains("discards these unsaved edits: M README.md; A notes.txt."),
            "{hint}"
        );
        assert_eq!(fx.ws.load_base().unwrap().unwrap().commit, "c1");
        assert_eq!(fx.read("README.md"), b"# mine\n");
    }

    #[tokio::test]
    async fn status_says_when_the_draft_moved_on_unless_it_equals_the_disk() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        let digest = draft().tree_digest;
        state.lock().unwrap().draft = draft_with("c5", b"# theirs\n");

        let result = status(&fx.ws).await.unwrap();
        assert_eq!(
            result,
            ToolResult::Status {
                app_id: "a1b2c3d4e5f6".into(),
                base_commit: "c1".into(),
                dirty: false,
                changed: Vec::new(),
                tree_digest: digest,
                behind: true,
                draft_commit: Some("c5".into()),
            }
        );
        let note = behind_note(&result).unwrap();
        assert!(
            note.starts_with("behind: the saved draft is at c5 and this disk is based on c1")
                && note.contains("run sync"),
            "{note}"
        );

        fx.write("README.md", b"# mine\n");
        let result = status(&fx.ws).await.unwrap();
        let ToolResult::Status {
            dirty,
            behind,
            ref changed,
            ..
        } = result
        else {
            panic!()
        };
        assert!(dirty && behind);
        assert_eq!(changed, &["M README.md"], "no note among the paths");
        assert!(behind_note(&result).unwrap().contains("sync with force"));

        // Another chat saved exactly these files: nothing is behind and nothing is unsaved.
        state.lock().unwrap().draft = draft_with("c6", b"# mine\n");
        let result = status(&fx.ws).await.unwrap();
        let ToolResult::Status {
            dirty,
            behind,
            ref base_commit,
            ref draft_commit,
            ..
        } = result
        else {
            panic!()
        };
        assert!(!dirty && !behind, "{result:?}");
        assert_eq!(
            (base_commit.as_str(), draft_commit.as_deref()),
            ("c6", Some("c6"))
        );
        assert_eq!(behind_note(&result), None);
        assert_eq!(
            fx.ws.load_base().unwrap().unwrap().commit,
            "c1",
            "status only reads"
        );
    }

    #[tokio::test]
    async fn sync_refuses_dirty_disks_unless_forced_and_keeps_ignored_dirs() {
        let (fx, state) = app_fixture().await;
        hydrate(&fx.ws).await.unwrap();
        fx.write("frontend/node_modules/pkg/index.js", b"installed");
        // A restore elsewhere moved the draft: README changed, dev.sh gone, a file added.
        state.lock().unwrap().draft = snapshot(
            "c5",
            &[
                ("README.md", b"# Restored\n", false),
                (
                    "frontend/src/App.tsx",
                    b"export const App = () => null;\r\n",
                    false,
                ),
                ("frontend/pnpm-lock.yaml", LOCK_V1, false),
                ("backend/main.py", b"print('hi')\n", false),
            ],
        );

        fx.write("local.txt", b"unsaved\n");
        let err = sync(&fx.ws, false).await.unwrap_err();
        assert_eq!(err.reason, reasons::WORKSPACE_DIRTY);
        assert!(err.message.contains("A local.txt"));
        assert!(fx.path("scripts/dev.sh").exists());

        let ToolResult::Synced { commit, files } = sync(&fx.ws, true).await.unwrap() else {
            panic!()
        };
        assert_eq!((commit.as_str(), files), ("c5", 4));
        assert_eq!(fx.read("README.md"), b"# Restored\n");
        assert!(!fx.path("scripts").exists(), "empty folder pruned");
        assert!(!fx.path("local.txt").exists());
        assert_eq!(fx.read("backend/main.py"), b"print('hi')\n");
        assert_eq!(fx.read("frontend/node_modules/pkg/index.js"), b"installed");
        let (dirty, _, digest, base_commit) = status_of(&fx).await;
        assert!(!dirty);
        assert_eq!(base_commit, "c5");
        assert_eq!(digest, state.lock().unwrap().draft.tree_digest);

        // A clean disk syncs without force.
        state.lock().unwrap().draft = snapshot("c6", &[("README.md", b"only\n", false)]);
        sync(&fx.ws, false).await.unwrap();
        assert_eq!(crate::test_support::tree(fx.root()).len(), 1);
    }
}
