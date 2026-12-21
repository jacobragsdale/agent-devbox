//! Wire types for managed applications: the app record, saves, releases,
//! access, confirmations, the deployer and gateway contracts, and the bounded
//! tool protocol spoken between the desktop MCP adapter and the in-pod helper.
//!
//! PostgreSQL and the per-target deployer are the only enforcement points.
//! GitHub stores source and runs builds; nothing here relies on a GitHub-side
//! approval, branch rule or environment.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::WorkspaceView;

/// Routes added for managed applications. `{app}` accepts the immutable app ID or the slug.
pub mod app_routes {
    // Builder-facing (same authentication as the workspace routes).
    pub const APPS: &str = "/api/v1/apps";
    pub const APP: &str = "/api/v1/apps/{app}";
    pub const APP_OPEN: &str = "/api/v1/apps/{app}/open";
    pub const APP_STOP: &str = "/api/v1/apps/{app}/stop";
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
    pub const ADMIN_HELD: &str = "/api/v1/admin/held";
    pub const ADMIN_HELD_RELEASE: &str = "/api/v1/admin/held/{workspace_id}/release";
    pub const ADMIN_RECONCILE: &str = "/api/v1/admin/reconcile";

    // In-pod helper (workspace token).
    pub const POD_APP: &str = "/api/v1/pod/app";
    pub const POD_APP_SOURCE: &str = "/api/v1/pod/app/source";
    pub const POD_APP_SAVE: &str = "/api/v1/pod/app/save";

    // Per-target deployer (deployer token). `{target}` is `dev` or `prod`.
    pub const DEPLOYER_DESIRED: &str = "/deployer/v1/{target}/desired";
    pub const DEPLOYER_BUILT: &str = "/deployer/v1/{target}/built";
    pub const DEPLOYER_OBSERVED: &str = "/deployer/v1/{target}/observed";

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
    pub const WRITER_SESSION_ACTIVE: &str = "writer_session_active";
    pub const WRITER_SESSION_REPLACED: &str = "writer_session_replaced";
    pub const WORKSPACE_HELD: &str = "workspace_held";
    pub const WORKSPACE_DIRTY: &str = "workspace_dirty";
    pub const APP_PAUSED: &str = "app_paused";
    pub const BUILD_NOT_READY: &str = "build_not_ready";
    pub const BUILD_FAILED: &str = "build_failed";
    pub const CONFIRMATION_PENDING: &str = "confirmation_pending";
    pub const APPROVAL_REQUIRED: &str = "approval_required";
    pub const NOT_REVIEWED: &str = "not_reviewed";
    pub const STALE_REVISION: &str = "stale_revision";
    pub const REVISION_MISMATCH: &str = "revision_mismatch";
    pub const PATH_OUTSIDE_PROJECT: &str = "path_outside_project";
    pub const READ_ONLY_PILOT: &str = "read_only_pilot";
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
}

/// Limits enforced on a save. The helper pre-checks them; the server enforces them.
pub mod limits {
    pub const MAX_SAVE_FILES: usize = 600;
    pub const MAX_SAVE_FILE_BYTES: usize = 512 * 1024;
    pub const MAX_SAVE_TOTAL_BYTES: usize = 12 * 1024 * 1024;
    /// One tool response never exceeds this many bytes of text.
    pub const MAX_TOOL_TEXT_BYTES: usize = 48 * 1024;
    /// A screenshot is re-encoded or downscaled until it fits.
    pub const MAX_SCREENSHOT_BYTES: usize = 900 * 1024;
    pub const REVIEW_TTL_HOURS: i64 = 72;
    pub const CONFIRMATION_TTL_MINUTES: i64 = 15;
    pub const EDITOR_SESSION_TTL_MINUTES: i64 = 30;
    pub const HELD_VOLUME_DAYS: i64 = 14;
}

/// Directory names that are never part of a saved project, at any depth. The helper skips
/// them when it collects a save and the server refuses them.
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

/// Project brief kept in every app repository and shown in `app status`.
pub const PROJECT_BRIEF_PATH: &str = "PROJECT.md";
/// Project settings read by the helper (preview and check commands).
pub const PROJECT_CONFIG_PATH: &str = "devbox.toml";
/// Root of the project inside a workspace.
pub const PROJECT_ROOT: &str = "/work/repo";
/// Helper state (base commit, preview log). Never saved.
pub const PROJECT_STATE_DIR: &str = "/work/.adb";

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskState {
    /// The disk matched the saved draft when it was last reported.
    Clean,
    /// The helper reported edits that are not in the saved draft.
    Dirty,
    /// The workspace stopped without reporting (lease expiry, revocation, crash).
    Unknown,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldVolumeView {
    pub workspace_id: String,
    pub app_id: String,
    pub owner_upn: String,
    pub reason: String,
    pub disk_state: DiskState,
    pub held_at: DateTime<Utc>,
    /// The disk is disposed of after this time unless an administrator acts.
    pub held_until: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorSession {
    /// The secret that proves a client holds the session. Only the answer to the `open`
    /// that issued or renewed it carries one. Status uses [`EditorSessionHolder`].
    pub id: String,
    pub holder_upn: String,
    pub expires_at: DateTime<Utc>,
}

/// Who holds the writer session, without the secret that proves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorSessionHolder {
    pub holder_upn: String,
    pub expires_at: DateTime<Utc>,
}

/// Everything a fresh chat needs to resume an app without history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppStatus {
    pub app: AppSummary,
    pub draft: DraftView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_state: Option<DiskState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor_session: Option<EditorSessionHolder>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<HeldVolumeView>,
    /// The release currently requested in production, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<ReleaseView>,
    /// Unexpired review deployments, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<ReleaseView>,
    pub prod_viewers: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_confirmations: Vec<ConfirmationView>,
    /// The project brief (`PROJECT.md`) from the saved draft, truncated to 4 KiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    /// One plain sentence the agent can say to the owner.
    pub summary: String,
    /// The single most useful next command or question.
    pub next_action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppOpenRequest {
    /// The writer session this chat already holds, to renew it. Two chats of the same
    /// person are different writers: without this or `take_over`, an app that has a live
    /// session answers `writer_session_active`.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Replace another chat's writer session. The old session's SSH connections are cut first.
    #[serde(default)]
    pub take_over: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppOpenResponse {
    pub app: AppSummary,
    pub workspace: WorkspaceView,
    pub editor_session: EditorSession,
    /// True when a new disk was created and will be filled from the saved draft.
    pub workspace_created: bool,
    pub draft_commit: String,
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
    /// True when a workspace disk exists and must run `sync` to show the restored draft.
    pub workspace_sync_required: bool,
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
    /// The draft commit this workspace was hydrated from or last saved as.
    pub expected_parent: String,
    pub files: Vec<SourceFile>,
    /// Entries on the disk that are not sent, with why: a file over the size limit, a link,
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
    /// The named files were refused and the rest was saved. The workspace stays dirty.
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

/// A saved tree sent to a workspace to fill an empty disk or to sync after a restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSnapshot {
    pub commit: String,
    pub tree_digest: String,
    pub files: Vec<SourceFile>,
}

/// What the helper needs to know about the app its workspace belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodAppContext {
    pub app_id: String,
    pub slug: String,
    pub name: String,
    pub template: String,
    pub template_version: String,
    pub draft_commit: String,
    pub draft_tree_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_saved_at: Option<DateTime<Utc>>,
    /// Frozen dependency files and the SHA-256 (hex) each must keep.
    pub frozen_files: Vec<FrozenFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenFile {
    pub path: String,
    pub sha256: String,
}

/// Sent with a helper-initiated stop so the server knows whether the disk is safe to recycle.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodStopRequest {
    /// `tree_digest` of the project files at the moment of the stop.
    #[serde(default)]
    pub tree_digest: Option<String>,
}

/// Canonical digest of a project tree, shared by the helper and the server.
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
    /// For each removed user, any group grant that still lets them in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub still_allowed_via: Vec<AccessCheckResponse>,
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
    pub held_volumes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminAppListResponse {
    pub apps: Vec<AdminAppRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminPauseRequest {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldListResponse {
    pub held: Vec<HeldVolumeView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldAction {
    /// Delete the disk now. The unsaved work is lost.
    Discard,
    /// Keep the disk for `days` more.
    Extend,
    /// Hand the disk back to its owner as a stopped workspace.
    Return,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldReleaseRequest {
    pub action: HeldAction,
    #[serde(default)]
    pub days: Option<u32>,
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
    /// Workflow artifact holding `image.tar` (OCI archive) and `evidence.json`.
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

// ---------------------------------------------------------------------------
// Tool protocol (desktop adapter <-> in-pod helper)
// ---------------------------------------------------------------------------
//
// The adapter starts `workspace-ctl tool-server` once over the managed SSH connection and
// keeps it. Each side writes one JSON object per line. The helper answers every request
// with exactly one `ToolReply` carrying the same `id`, in any order. Stdout carries nothing
// but replies. Every path is relative to the project root, `/work/repo`.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRequest {
    pub id: u64,
    #[serde(flatten)]
    pub op: ToolOp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ToolOp {
    /// Protocol handshake. The helper replies with `ToolResult::Hello`.
    Hello,
    Read {
        path: String,
        /// 1-based first line. Defaults to 1.
        #[serde(default)]
        offset: Option<u32>,
        /// Maximum lines. Defaults to 400.
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Create or replace a whole file.
    Write {
        path: String,
        content: String,
        /// Revision the caller last read. `None` means the file must not exist.
        #[serde(default)]
        expected_revision: Option<String>,
    },
    /// Replace exact text in a file.
    Edit {
        path: String,
        expected_revision: String,
        edits: Vec<TextEdit>,
    },
    Delete {
        path: String,
        expected_revision: String,
    },
    List {
        /// Directory relative to the project root. Empty means the root.
        #[serde(default)]
        path: String,
        #[serde(default)]
        depth: Option<u32>,
    },
    Search {
        /// Regular expression.
        pattern: String,
        /// Optional glob limiting which files are searched.
        #[serde(default)]
        glob: Option<String>,
        #[serde(default)]
        max_results: Option<u32>,
    },
    /// Run a shell command in the project. Output is the bounded tail.
    Run {
        command: String,
        /// Directory relative to the project root.
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        timeout_secs: Option<u32>,
    },
    /// Stop a running `Run` by its request ID.
    Cancel {
        target: u64,
    },
    Preview {
        action: PreviewAction,
    },
    Screenshot {
        /// Path on the preview, such as `/` or `/milestones?team=ops`.
        #[serde(default)]
        path: String,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
    },
    /// Run the template's checks (types, tests, frozen dependencies).
    Check,
    /// Save the project as a draft checkpoint.
    Save {
        request_id: String,
        #[serde(default)]
        message: Option<String>,
    },
    /// Replace the project files with the saved draft. Refused while dirty unless `force`.
    Sync {
        #[serde(default)]
        force: bool,
    },
    /// Report base commit and whether the disk differs from it.
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub old: String,
    pub new: String,
    /// Replace every occurrence. Otherwise `old` must occur exactly once.
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewAction {
    Start,
    Status,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReply {
    pub id: u64,
    #[serde(flatten)]
    pub outcome: ToolOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolOutcome {
    Ok { ok: bool, result: Box<ToolResult> },
    Err { ok: bool, error: ToolError },
}

impl ToolOutcome {
    pub fn ok(result: ToolResult) -> Self {
        Self::Ok {
            ok: true,
            result: Box::new(result),
        }
    }

    pub fn err(reason: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Err {
            ok: false,
            error: ToolError {
                reason: reason.into(),
                message: message.into(),
                hint: None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolError {
    /// `not_found`, `invalid_input`, `timeout`, `cancelled`, `internal`, or a `reasons::*` value.
    pub reason: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolResult {
    Hello {
        protocol: u32,
        app_id: String,
        base_commit: String,
        project_root: String,
        preview_port: u16,
    },
    File {
        path: String,
        content: String,
        /// `sha256:<hex>` of the whole file. Pass it back as `expected_revision`.
        revision: String,
        total_lines: u32,
        first_line: u32,
        truncated: bool,
    },
    Written {
        path: String,
        revision: String,
        #[serde(default)]
        replacements: u32,
    },
    Deleted {
        path: String,
    },
    Listing {
        entries: Vec<ListEntry>,
        truncated: bool,
    },
    Matches {
        matches: Vec<SearchMatch>,
        truncated: bool,
    },
    Ran {
        exit_code: i32,
        /// Bounded tail of stdout then stderr.
        stdout: String,
        stderr: String,
        truncated: bool,
        duration_ms: u64,
    },
    Cancelled {
        target: u64,
    },
    Preview {
        running: bool,
        healthy: bool,
        port: u16,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        log_tail: String,
    },
    Screenshot {
        mime: String,
        data_b64: String,
        width: u32,
        height: u32,
        /// Console errors and failed requests seen while the page loaded.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        page_errors: Vec<String>,
    },
    Checked {
        passed: bool,
        checks: Vec<CheckResult>,
    },
    Saved(SaveResponse),
    Synced {
        commit: String,
        files: u32,
    },
    Status {
        app_id: String,
        base_commit: String,
        dirty: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changed: Vec<String>,
        tree_digest: String,
        /// The saved draft moved on since this disk was based on `base_commit`.
        #[serde(default)]
        behind: bool,
        /// The saved draft's head, when the helper could reach the API.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draft_commit: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListEntry {
    pub path: String,
    pub dir: bool,
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub path: String,
    pub line: u32,
    pub text: String,
}

pub const TOOL_PROTOCOL_VERSION: u32 = 1;
/// Port the template's dev server listens on inside the workspace.
pub const PREVIEW_PORT: u16 = 5173;
/// Environment variable that carries the writer session to `ssh-proxy`.
pub const EDITOR_SESSION_ENV: &str = "AGENT_DEVBOX_EDITOR_SESSION";
/// Header the CLI sends on the tunnel-ticket request for an app workspace.
pub const EDITOR_SESSION_HEADER: &str = "x-adb-editor-session";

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
    fn tool_request_and_reply_round_trip_as_single_lines() {
        let req = ToolRequest {
            id: 7,
            op: ToolOp::Edit {
                path: "frontend/src/App.tsx".into(),
                expected_revision: "sha256:ab".into(),
                edits: vec![TextEdit {
                    old: "a\r\nb".into(),
                    new: "c".into(),
                    replace_all: false,
                }],
            },
        };
        let line = serde_json::to_string(&req).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(serde_json::from_str::<ToolRequest>(&line).unwrap(), req);
        assert!(line.contains("\"op\":\"edit\""));

        let reply = ToolReply {
            id: 7,
            outcome: ToolOutcome::ok(ToolResult::Written {
                path: "frontend/src/App.tsx".into(),
                revision: "sha256:cd".into(),
                replacements: 1,
            }),
        };
        let line = serde_json::to_string(&reply).unwrap();
        assert_eq!(serde_json::from_str::<ToolReply>(&line).unwrap(), reply);

        let err = ToolReply {
            id: 8,
            outcome: ToolOutcome::err(reasons::REVISION_MISMATCH, "file changed"),
        };
        let line = serde_json::to_string(&err).unwrap();
        assert_eq!(serde_json::from_str::<ToolReply>(&line).unwrap(), err);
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
