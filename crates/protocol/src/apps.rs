//! Wire types for managed applications: the app record, saves, releases,
//! access, confirmations, and the deployer and gateway contracts.
//!
//! PostgreSQL and the per-target deployer are the only enforcement points.
//! GitHub stores source and runs builds; nothing here relies on a GitHub-side
//! approval, branch rule or environment.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Routes added for managed applications. `{app}` accepts the immutable app ID or the slug.
pub mod app_routes {
    // Builder-facing: the signed-in owner.
    pub const APPS: &str = "/api/v1/apps";
    pub const APP: &str = "/api/v1/apps/{app}";
    pub const APP_SOURCE: &str = "/api/v1/apps/{app}/source";
    pub const APP_SAVE: &str = "/api/v1/apps/{app}/save";
    pub const APP_PREVIEW: &str = "/api/v1/apps/{app}/preview";
    pub const APP_PREVIEW_SCREENSHOT: &str = "/api/v1/apps/{app}/preview/screenshot";
    pub const APP_HISTORY: &str = "/api/v1/apps/{app}/history";
    pub const APP_RESTORE: &str = "/api/v1/apps/{app}/restore";
    pub const APP_RELEASES: &str = "/api/v1/apps/{app}/releases";
    pub const APP_RELEASE: &str = "/api/v1/apps/{app}/releases/{number}";
    pub const APP_RELEASE_PROMOTE: &str = "/api/v1/apps/{app}/releases/{number}/promote";
    pub const APP_ROLLBACK: &str = "/api/v1/apps/{app}/rollback";
    pub const APP_ACCESS: &str = "/api/v1/apps/{app}/access";
    pub const APP_ACCESS_CHECK: &str = "/api/v1/apps/{app}/access/check";
    pub const CONFIRMATION: &str = "/api/v1/confirmations/{id}";

    // Administrator.
    pub const ADMIN_APPS: &str = "/api/v1/admin/apps";
    pub const ADMIN_APP_PAUSE: &str = "/api/v1/admin/apps/{app}/pause";
    pub const ADMIN_APP_RESUME: &str = "/api/v1/admin/apps/{app}/resume";
    pub const ADMIN_RECONCILE: &str = "/api/v1/admin/reconcile";

    // Per-target deployer (deployer token). `{target}` is `dev` or `prod`.
    pub const DEPLOYER_DESIRED: &str = "/deployer/v1/{target}/desired";
    pub const DEPLOYER_BUILT: &str = "/deployer/v1/{target}/built";
    pub const DEPLOYER_OBSERVED: &str = "/deployer/v1/{target}/observed";
    // Previews run on the dev target only, so these take the dev deployer's token.
    pub const DEPLOYER_PREVIEWS: &str = "/deployer/v1/dev/previews";
    pub const DEPLOYER_PREVIEW: &str = "/deployer/v1/dev/previews/{app_id}";
    pub const DEPLOYER_RELEASE_SOURCE: &str = "/deployer/v1/dev/releases/{release_id}/source";
    pub const DEPLOYER_PREVIEW_SOURCE: &str = "/deployer/v1/dev/previews/{app_id}/source";

    // Forward-auth proxy. The proxy calls AUTHZ for every request to an app origin and
    // routes `/_adb/*` on every app origin to the API.
    pub const GATEWAY_AUTHZ: &str = "/gateway/v1/authz";
    pub const GATEWAY_LOGIN: &str = "/gateway/v1/login";
    /// On the app origin. Sets the pre-login cookie, then sends the browser to
    /// `GATEWAY_LOGIN` on the management site.
    pub const GATEWAY_APP_LOGIN: &str = "/_adb/login";
    pub const GATEWAY_CALLBACK: &str = "/_adb/callback";
    pub const GATEWAY_LOGOUT: &str = "/_adb/logout";

    // Signed-in browser pages on the management site (never on an app origin).
    pub const PORTAL_CONFIRM: &str = "/portal/confirm/{id}";
    pub const PORTAL_ADMIN: &str = "/portal/admin";
}

/// Stable `error.details.reason` values. Agents branch on these, so never rename one.
pub mod reasons {
    pub const DEPENDENCIES_FROZEN: &str = "dependencies_frozen";
    pub const SAVE_PARENT_MISMATCH: &str = "save_parent_mismatch";
    pub const SAVE_TOO_LARGE: &str = "save_too_large";
    pub const APP_PAUSED: &str = "app_paused";
    pub const BUILD_NOT_READY: &str = "build_not_ready";
    pub const BUILD_FAILED: &str = "build_failed";
    pub const NOT_REVIEWED: &str = "not_reviewed";
    /// The database was restored from a backup and `admin reconcile` has not run yet.
    pub const RESTORE_PENDING: &str = "restore_pending";
    /// A restore is reconciled only against what the deployers run now.
    pub const DEPLOYER_NOT_REPORTED: &str = "deployer_not_reported";
    /// Another source read or save of the same app is in flight.
    pub const APP_BUSY: &str = "app_busy";
    /// The app's template version is not installed, so its frozen files are unknown.
    pub const TEMPLATE_UNKNOWN: &str = "template_unknown";
    /// A display name matches more than one grant.
    pub const AMBIGUOUS_NAME: &str = "ambiguous_name";

    // `RejectedFile.reason` values.
    pub const FILE_SECRET: &str = "secret_detected";
    pub const FILE_TOO_LARGE: &str = "file_too_large";
    pub const FILE_PATH_NOT_ALLOWED: &str = "path_not_allowed";
    pub const FILE_WORKFLOW: &str = "workflow_file";
    pub const FILE_BINARY: &str = "binary_not_allowed";
    pub const FILE_FROZEN: &str = "frozen_file_changed";
    /// A file the platform keeps at the template's version, such as the build settings.
    pub const FILE_MANAGED: &str = "platform_file";
    /// A package manifest or lockfile that is not the template's own.
    pub const FILE_DEPENDENCY: &str = "dependency_file";
}

/// Limits the server enforces on a save, and how long things last.
pub mod limits {
    pub const MAX_SAVE_FILES: usize = 600;
    pub const MAX_SAVE_FILE_BYTES: usize = 512 * 1024;
    pub const MAX_SAVE_TOTAL_BYTES: usize = 12 * 1024 * 1024;
    pub const REVIEW_TTL_HOURS: i64 = 72;
    /// A day: the approver is another person, who gets the link by chat. A confirmation names
    /// one release or one person, and a newer request replaces it.
    pub const CONFIRMATION_TTL_MINUTES: i64 = 24 * 60;
    /// A preview nobody pushed to for this long stops. The next push starts it again.
    pub const PREVIEW_IDLE_HOURS: i64 = 4;
    /// Previews that run at once, of one owner and of everybody. One more stops the one
    /// that was pushed to longest ago. Reviews and release builds need the rest of the
    /// dev quota. PORT: raise `PREVIEWS_IN_ALL` together with that quota.
    pub const PREVIEWS_PER_OWNER: i64 = 5;
    pub const PREVIEWS_IN_ALL: i64 = 30;
    /// Releases of one owner that may wait for their build. Builds run one after another.
    pub const UNBUILT_PER_OWNER: i64 = 4;
    /// Longest a preview request may wait for news before it answers with what is known.
    pub const PREVIEW_MAX_WAIT_SECS: u64 = 25;
    pub const MAX_SCREENSHOT_BYTES: usize = 4 * 1024 * 1024;
}

/// Directory names that are never part of a saved project, at any depth. The server refuses
/// them; a client skips them when it collects a save.
pub const SAVE_IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".ruff_cache",
    ".mypy_cache",
    ".adb",
    "test-results",
    "playwright-report",
    "coverage",
];

/// Folder beside an app's files with documentation the platform provides. Never saved.
pub const REFERENCE_DIR: &str = "reference";

/// File names that declare or lock packages. Only the template's own are ever used, so a
/// new one is named and left out of a save, wherever it is.
pub const DEPENDENCY_FILES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "bun.lock",
    "requirements.txt",
    "pyproject.toml",
    "uv.lock",
    "poetry.lock",
    "pipfile",
    "pipfile.lock",
];

/// Project brief kept in every app repository and shown in `app status`.
pub const PROJECT_BRIEF_PATH: &str = "PROJECT.md";
/// Draft saves advance this branch. `main` moves only when a release reaches production.
pub const DRAFT_BRANCH: &str = "draft";
pub const RELEASED_BRANCH: &str = "main";

// ---------------------------------------------------------------------------
// Application
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppState {
    Active,
    /// Suspended by an administrator. Pause wins over any rollout and denies every viewer.
    Paused,
}

/// The four pilot roles. Owner is a column on the app, viewer is a grant, approver and
/// administrator come from two configured directory groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppRole {
    Owner,
    Viewer,
    Approver,
    Admin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Dev,
    Prod,
}

impl Target {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Prod => "prod",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "dev" => Some(Self::Dev),
            "prod" => Some(Self::Prod),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSummary {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub purpose: String,
    pub sbu: String,
    pub env_id: String,
    pub owner_id: String,
    pub owner_upn: String,
    pub state: AppState,
    pub template: String,
    pub template_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_release: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prod_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_saved_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppCreateRequest {
    /// Client-chosen idempotency key. Retrying with the same value returns the same app.
    pub request_id: String,
    pub name: String,
    pub purpose: String,
    pub env_id: String,
    #[serde(default)]
    pub template: Option<String>,
    /// Stable URL slug. Derived from the name when omitted.
    #[serde(default)]
    pub slug: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppCreateResponse {
    pub app: AppSummary,
    pub created: bool,
    pub draft_commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppListResponse {
    pub apps: Vec<AppSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftView {
    pub commit: String,
    pub saved_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// True when the draft has commits that are in no release.
    pub ahead_of_latest_release: bool,
}

/// Everything a fresh chat needs to resume an app without history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppStatus {
    pub app: AppSummary,
    pub draft: DraftView,
    /// The release currently requested in production, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<ReleaseView>,
    /// Unexpired review deployments, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<ReleaseView>,
    pub prod_viewers: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_confirmations: Vec<ConfirmationView>,
    /// The owner's preview, if there ever was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewView>,
    /// The project brief (`PROJECT.md`) from the saved draft, truncated to 4 KiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    /// One plain sentence the agent can say to the owner.
    pub summary: String,
    /// The single most useful next command or question.
    pub next_action: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointView {
    pub commit: String,
    pub message: String,
    pub saved_at: DateTime<Utc>,
    pub author_upn: String,
    /// Release numbers built from this commit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub releases: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppHistoryResponse {
    pub checkpoints: Vec<CheckpointView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRestoreRequest {
    pub request_id: String,
    /// Commit whose tree becomes the new draft head. History is appended, never rewritten.
    pub commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRestoreResponse {
    pub draft: DraftView,
    pub restored_from: String,
}

// ---------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFile {
    /// Forward-slash path relative to the project root.
    pub path: String,
    #[serde(default)]
    pub executable: bool,
    /// Base64 (standard alphabet, padded) file bytes.
    pub content_b64: String,
}

/// A save is the complete project tree. A path that is absent is deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveRequest {
    /// Idempotency key. A retry with the same value reproduces the same commit.
    pub request_id: String,
    #[serde(default)]
    pub message: Option<String>,
    /// The draft commit these files were read from or last saved as.
    pub expected_parent: String,
    pub files: Vec<SourceFile>,
    /// Entries in the folder that are not sent, with why: a file over the size limit, a link,
    /// a special file or a name that is not a project path. The server returns each as
    /// rejected and keeps what the draft has at or below that path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<RejectedFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveStatus {
    /// Every file was saved.
    Saved,
    /// The named files were refused and the rest was saved.
    SavedPartial,
    /// The tree equals the draft head. No commit was made.
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedFile {
    pub path: String,
    /// One of the `reasons::FILE_*` values.
    pub reason: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveResponse {
    pub status: SaveStatus,
    pub commit: String,
    pub parent: String,
    pub saved_at: DateTime<Utc>,
    /// `tree_digest` of the tree that is now the draft head.
    pub tree_digest: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<RejectedFile>,
}

/// A saved project tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSnapshot {
    pub commit: String,
    /// Digest of the whole tree, managed files included.
    pub tree_digest: String,
    /// The whole tree, or with `view=folder` only what a builder edits.
    pub files: Vec<SourceFile>,
    /// Paths the platform keeps at the template's version: lockfiles, manifests and build
    /// settings. A save that leaves one out keeps it as it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed: Vec<String>,
    /// With `view=folder`: read-only documentation for `reference/`, paths relative to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference: Vec<SourceFile>,
}

// ---------------------------------------------------------------------------
// Preview
// ---------------------------------------------------------------------------

/// Asks for a saved commit to be shown on the app's private preview address. Repeating it
/// is harmless, and it wakes a preview that stopped because nobody used it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewRequest {
    /// Defaults to the draft head.
    #[serde(default)]
    pub commit: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewState {
    /// Requested. No runner has reported on this commit yet.
    Waiting,
    Building,
    /// The address shows this commit.
    Ready,
    /// This commit does not build or start. The address still shows the last one that did.
    Failed,
    /// Nobody used the preview for a while, so it was stopped.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewCheckState {
    Running,
    Passed,
    Failed,
    /// Not run, because something it needs failed.
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewCheck {
    /// Plain words, such as `page tests`.
    pub name: String,
    pub state: PreviewCheckState,
    /// What failed, with paths as they are in the app's folder.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// What a runner says about one commit. It may send several as work goes on. The last one
/// has `finished` set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewReport {
    pub commit: String,
    pub state: PreviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<PreviewCheck>,
    pub finished: bool,
    /// The platform failed, not the app. It is tried again, and a later report replaces this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub platform_failure: bool,
    /// PNG of the first page. Left out while there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_b64: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewView {
    pub commit: String,
    pub state: PreviewState,
    /// Only the app's owner can open it.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<PreviewCheck>,
    /// True when nothing about this commit will change by itself any more.
    pub finished: bool,
    /// The platform failed, not the app. It is tried again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub platform_failure: bool,
    pub has_screenshot: bool,
    pub requested_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewScreenshot {
    pub commit: String,
    pub png_b64: String,
}

/// A preview the dev deployer must keep running. One that is not listed is stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredPreview {
    pub app_id: String,
    pub slug: String,
    pub commit: String,
    pub template: String,
    pub template_version: String,
    /// Hostname the gateway routes to this preview.
    pub host: String,
    /// True when the last report on this commit was not a finished one.
    pub needs_report: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredPreviews {
    /// Changes whenever the list does. Send it back as `since` with `wait` to be answered
    /// when there is something new.
    pub cursor: String,
    pub previews: Vec<DesiredPreview>,
}

/// The preview's name under the review domain. A review host ends in `-r<number>-<6 random>`,
/// so the two never meet.
pub fn preview_label(slug: &str) -> String {
    format!("{slug}-preview")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenFile {
    pub path: String,
    pub sha256: String,
}

/// Longest slug: it is also a DNS label, with a release suffix added on review addresses.
pub const MAX_APP_SLUG_LEN: usize = 32;

pub fn is_valid_app_slug(slug: &str) -> bool {
    slug.len() <= MAX_APP_SLUG_LEN && crate::catalog::is_valid_slug(slug)
}

/// Canonical digest of a project tree.
///
/// `entries` are `(path, executable, sha256_hex_of_content)`. The digest is the SHA-256 of
/// the entries sorted by path, one line each: `<100755|100644> <sha256> <path>\n`.
pub fn tree_digest<'a, I>(entries: I) -> String
where
    I: IntoIterator<Item = (&'a str, bool, &'a str)>,
{
    let mut rows: Vec<(&str, bool, &str)> = entries.into_iter().collect();
    rows.sort_by(|a, b| a.0.cmp(b.0));
    let mut hasher = Sha256::new();
    for (path, executable, sha) in rows {
        let mode = if executable { "100755" } else { "100644" };
        hasher.update(format!("{mode} {sha} {path}\n").as_bytes());
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// True when `path` is `entry` or lies below it.
pub fn is_at_or_below(path: &str, entry: &str) -> bool {
    path.strip_prefix(entry)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// True for a relative, forward-slash project path with no `.`/`..`/empty segments, no
/// backslash, NUL or control characters, at most 240 bytes.
pub fn is_valid_project_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 240 || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    if path.chars().any(|c| c == '\\' || c.is_control()) {
        return false;
    }
    path.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

// ---------------------------------------------------------------------------
// Releases
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
    /// Recorded, workflow not yet dispatched.
    Pending,
    Dispatched,
    Running,
    /// The image exists in the dev registry under the recorded digest.
    Built,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestedState {
    /// Not requested on this target.
    None,
    Serve,
    /// Compute removed, record kept (expired review, superseded release, rollback source).
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedState {
    /// The deployer has not reported this release on this target.
    Unknown,
    Progressing,
    Serving,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetState {
    pub requested: RequestedState,
    pub observed: ObservedState,
    /// The per-app, per-target revision the request was made at.
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseView {
    pub app_id: String,
    pub number: u32,
    /// Opaque ID passed to the build workflow and used to find its run.
    pub release_id: String,
    pub source_commit: String,
    pub build: BuildStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_run_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    pub dev: TargetState,
    pub prod: TargetState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_confirmed_at: Option<DateTime<Utc>>,
    pub created_by_upn: String,
    pub created_at: DateTime<Utc>,
}

/// `deploy dev`: freeze a saved commit, build it once and serve it for review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseCreateRequest {
    pub request_id: String,
    /// Defaults to the draft head.
    #[serde(default)]
    pub commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseListResponse {
    pub releases: Vec<ReleaseView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasePromoteRequest {
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackRequest {
    pub request_id: String,
    /// Release number to return to. Defaults to the previous release that served healthily.
    #[serde(default)]
    pub to: Option<u32>,
}

/// Returned by every operation that needs a person to confirm in the browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmationRequired {
    pub confirmation: ConfirmationView,
    /// Further confirmations that must also complete (the approver's, for a new audience).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_required: Vec<ConfirmationView>,
}

// ---------------------------------------------------------------------------
// Access and confirmations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    User,
    Group,
}

/// Where a viewer grant applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum AccessScope {
    /// The stable production URL.
    Prod,
    /// One review deployment. Named users only; expires with the review.
    Review { release: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantView {
    pub principal_kind: PrincipalKind,
    /// Stable directory ID (AD objectGUID or Entra object ID).
    pub principal_id: String,
    pub display_name: String,
    pub scope: AccessScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub granted_by_upn: String,
    pub granted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessListResponse {
    pub app_id: String,
    pub owner_upn: String,
    /// Increments on every effective change. Confirmations are bound to it.
    pub access_revision: u64,
    pub grants: Vec<GrantView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessChangeRequest {
    pub request_id: String,
    pub scope: AccessScope,
    /// UPNs, sAMAccountNames or group names to resolve and add. Needs confirmation.
    #[serde(default)]
    pub add: Vec<String>,
    /// Principals to remove. Takes effect at once, without confirmation.
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessChangeResponse {
    pub access_revision: u64,
    pub removed: Vec<GrantView>,
    /// For each user named in `remove`, any group grant that still lets them in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub still_allowed_via: Vec<AccessCheckResponse>,
    /// What would have let someone named in `remove` in and still waited to be confirmed. Those
    /// links no longer work.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withdrawn: Vec<String>,
    /// Present when `add` was not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<ConfirmationRequired>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessCheckResponse {
    pub principal_id: String,
    pub display_name: String,
    pub scope: AccessScope,
    pub allowed: bool,
    /// Why: `owner`, `direct grant`, `group <name>`, or the reason for denial.
    pub via: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationKind {
    /// Owner confirms new viewers.
    Grant,
    /// Approver accepts a new production audience and the data mode. Never the owner.
    AudienceApproval,
    /// Owner confirms promoting one built release to production.
    Release,
    /// Owner confirms returning production to an earlier release.
    Rollback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationState {
    Pending,
    Confirmed,
    Rejected,
    Expired,
    /// Its bound inputs changed (new access revision, different digest) before it was used.
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmationView {
    pub id: String,
    pub app_id: String,
    pub kind: ConfirmationKind,
    pub state: ConfirmationState,
    /// Who must act: `owner` or `approver`.
    pub required_role: AppRole,
    /// The exact change in plain words, as shown on the page.
    pub summary: String,
    /// Page on the management site where a signed-in person confirms.
    pub url: String,
    pub expires_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_by_upn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<DateTime<Utc>>,
}

// ---------------------------------------------------------------------------
// Administration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminAppRow {
    pub app: AppSummary,
    pub repo_id: u64,
    pub repo_full_name: String,
    pub draft_commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<ReleaseView>,
    pub reviews: u32,
    pub prod_grants: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminAppListResponse {
    pub apps: Vec<AdminAppRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminPauseRequest {
    pub reason: String,
}

/// Result of comparing PostgreSQL with stamped repositories and observed deployments.
/// Run after restoring a backup: nothing here grants access by itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    /// Apps found on stamped repositories that the database does not know.
    pub apps_rediscovered: Vec<String>,
    /// Draft heads on the source host that are newer than the database pointer.
    pub drafts_advanced: Vec<String>,
    /// Releases the deployer observes that the database did not record, now recorded.
    pub releases_rediscovered: Vec<String>,
    /// Grants the database cannot prove (rediscovered apps have none; restored ones are
    /// suspended until an owner reconfirms them).
    pub grants_unproven: Vec<String>,
    /// Confirmations invalidated because they predate the restore.
    pub confirmations_invalidated: u32,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------------------
// Deployer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Serve,
    /// Keep the record and routing identity, run no compute (admin pause).
    Paused,
    /// Remove compute and routing (expired review, superseded release).
    Absent,
}

/// A build the dev deployer must turn into a registry image before it can serve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRef {
    pub release_id: String,
    pub run_id: u64,
    pub run_attempt: u32,
    /// Workflow artifact holding `image.tar` (OCI archive) and `evidence.json`. Empty when
    /// the dev deployer builds the release itself.
    pub artifact_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredDeployment {
    pub app_id: String,
    pub slug: String,
    pub release_number: u32,
    pub release_id: String,
    pub source_commit: String,
    pub repo_id: u64,
    /// Names the images a release of this app is built with.
    #[serde(default)]
    pub template: String,
    pub template_version: String,
    /// Per-app, per-target revision. The deployer refuses to apply a revision lower than
    /// the one stamped on the live Deployment.
    pub revision: u64,
    pub state: DesiredState,
    /// Hostname the gateway routes to this deployment.
    pub host: String,
    /// `sha256:...`. Absent until the build is imported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// Present on the dev target while the image still has to be imported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredResponse {
    pub target: Target,
    /// Changes with `deployments`. A deployer sends it back as `since`, with `wait` seconds, and
    /// is answered as soon as something else is asked for.
    #[serde(default)]
    pub cursor: String,
    pub generated_at: DateTime<Utc>,
    pub deployments: Vec<DesiredDeployment>,
}

/// What the build wrote next to the image. The importer cross-checks every field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildEvidence {
    pub app_id: String,
    pub release_id: String,
    pub repo_id: u64,
    pub source_commit: String,
    pub recipe_version: String,
    pub pipeline_commit: String,
    pub run_id: u64,
    pub run_attempt: u32,
    /// SHA-256 (hex) of `image.tar`.
    pub image_tar_sha256: String,
    #[serde(default)]
    pub checks: Vec<CheckResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltReport {
    pub app_id: String,
    pub release_id: String,
    pub image_digest: String,
    pub evidence: BuildEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildFailedReport {
    pub app_id: String,
    pub release_id: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum BuiltOutcome {
    Imported(BuiltReport),
    Failed(BuildFailedReport),
}

/// Labels and annotations the deployer stamps on every Deployment it owns, so a restored
/// database can rediscover what is running.
pub mod stamps {
    pub const LABEL_MANAGED: &str = "agent-devbox.io/managed-app";
    pub const LABEL_APP_ID: &str = "agent-devbox.io/app-id";
    pub const LABEL_TARGET: &str = "agent-devbox.io/target";
    pub const ANN_RELEASE: &str = "agent-devbox.io/release-number";
    pub const ANN_RELEASE_ID: &str = "agent-devbox.io/release-id";
    pub const ANN_SOURCE: &str = "agent-devbox.io/source-commit";
    pub const ANN_DIGEST: &str = "agent-devbox.io/image-digest";
    pub const ANN_REVISION: &str = "agent-devbox.io/revision";
    pub const ANN_REPO_ID: &str = "agent-devbox.io/repo-id";
    pub const ANN_SLUG: &str = "agent-devbox.io/slug";
    pub const ANN_HOST: &str = "agent-devbox.io/host";

    // Repository custom properties.
    pub const REPO_APP_ID: &str = "adb-app-id";
    pub const REPO_SLUG: &str = "adb-slug";
    /// The app's environment: which network and access rule it gets back after a restore.
    pub const REPO_ENV_ID: &str = "adb-env-id";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedDeployment {
    pub app_id: String,
    pub release_number: u32,
    pub release_id: String,
    pub source_commit: String,
    pub revision: u64,
    pub state: ObservedState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedReport {
    /// Every managed Deployment on the target. An app missing here is observed absent.
    pub deployments: Vec<ObservedDeployment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedAck {
    pub accepted: u32,
    /// Reports whose revision is older than the recorded one.
    pub stale: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_digest_is_order_independent_and_mode_sensitive() {
        let a = tree_digest([("b.txt", false, "22"), ("a.txt", false, "11")]);
        let b = tree_digest([("a.txt", false, "11"), ("b.txt", false, "22")]);
        assert_eq!(a, b);
        assert!(a.starts_with("sha256:"));
        let c = tree_digest([("a.txt", true, "11"), ("b.txt", false, "22")]);
        assert_ne!(a, c);
    }

    #[test]
    fn project_paths_are_confined() {
        for good in [
            "a",
            "frontend/src/App.tsx",
            "backend/app/main.py",
            ".gitignore",
        ] {
            assert!(is_valid_project_path(good), "{good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "a/",
            "a\\b",
            "a/./b",
            "a\nb",
        ] {
            assert!(!is_valid_project_path(bad), "{bad}");
        }
    }

    #[test]
    fn access_scope_serializes_with_a_target_tag() {
        let v = serde_json::to_value(AccessScope::Review { release: 7 }).unwrap();
        assert_eq!(v["target"], "review");
        assert_eq!(v["release"], 7);
        assert_eq!(
            serde_json::to_value(AccessScope::Prod).unwrap()["target"],
            "prod"
        );
    }
}
