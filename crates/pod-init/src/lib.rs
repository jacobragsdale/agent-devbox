use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use agent_devbox_protocol::{
    app_routes, is_sha256_prefixed, is_valid_slug, is_valid_workspace_id, redact_json, routes,
    sha256_prefixed, workspace_ssh_principal, Envelope, ErrorBody, ErrorCode, ExitCode,
    PodStopRequest, WorkspaceExtendRequest, WorkspaceView, PROJECT_ROOT,
};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use zip::ZipArchive;

pub mod api;
pub mod appctl;
pub mod config;
pub mod files;
pub mod preview;
pub mod process;
pub mod project;
pub mod screenshot;
pub mod tools;
mod util;

#[cfg(test)]
mod test_support;

pub use api::PodApi;
pub use project::{AppWorkspace, BaseState, HydrateOutcome};
pub use util::reason as tool_reasons;

pub const DEFAULT_WORK_DIR: &str = "/work";
pub const DEFAULT_RUNTIME_DIR: &str = "/opt/agent-devbox/runtime";
pub const DEFAULT_SKILLS_DIR: &str = "/opt/agent-devbox/skills";
pub const DEFAULT_HOST_KEY_PATH: &str = "/opt/agent-devbox/runtime/ssh_host_ed25519_key";
pub const DEFAULT_USER_CA_PUBKEY_PATH: &str = "/opt/agent-devbox/runtime/user_ca.pub";
pub const DEFAULT_TOKEN_FILE: &str = "/run/agent-devbox/ssh/workspace_token";
pub const DEFAULT_SSH_USER: &str = "dev";
pub const DEFAULT_SSH_PORT: u16 = 2222;

const MAX_SKILL_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SKILL_ENTRIES: usize = 1024;
const MAX_SKILL_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SKILL_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Parsed `<namespace>/<name>=sha256:<64 hex>` skill installation spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInstallSpec {
    pub namespace: String,
    pub name: String,
    pub digest: String,
}

impl SkillInstallSpec {
    pub fn parse(raw: &str) -> Result<Self> {
        let Some((id, digest)) = raw.split_once('=') else {
            bail!("invalid skill spec `{raw}`: expected `<ns>/<name>=sha256:<hex>`");
        };
        let Some((namespace, name)) = id.split_once('/') else {
            bail!("invalid skill id `{id}`: expected `<ns>/<name>`");
        };
        if !is_valid_slug(namespace) || !is_valid_slug(name) {
            bail!("invalid skill id `{id}`: namespace and name must be valid slugs");
        }
        if !is_sha256_prefixed(digest) {
            bail!("invalid skill digest for `{id}`: expected `sha256:<64 lowercase hex>`");
        }
        Ok(Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
            digest: digest.to_string(),
        })
    }

    pub fn id(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }
}

/// Configuration for the pod `init` subcommand.
#[derive(Debug, Clone)]
pub struct InitConfig {
    pub work_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub skills_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub workspace_id: String,
    pub generation: u64,
    pub host_key_path: PathBuf,
    pub user_ca_pubkey_path: PathBuf,
    pub ssh_user: String,
    pub ssh_port: u16,
    pub api_url: Option<String>,
    pub token_file: PathBuf,
    pub skills: Vec<SkillInstallSpec>,
}

/// Paths created/written during `init`.
#[derive(Debug, Clone)]
pub struct InitSummary {
    pub repo_dir: PathBuf,
    pub home_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub agents_skills_link: PathBuf,
    pub sshd_config_path: PathBuf,
    pub principals_path: PathBuf,
    pub principal: String,
    pub installed_skills: Vec<String>,
    /// What filling the project from the app's saved draft did, when it was attempted.
    pub hydrated: Option<HydrateOutcome>,
}

fn stage_helper(dir: &Path) -> Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    let pod = dir.join("agent-devbox-pod");
    let tmp = dir.join(".agent-devbox-pod.tmp");
    if let Err(err) = fs::copy(std::env::current_exe()?, &tmp) {
        if matches!(
            err.kind(),
            std::io::ErrorKind::ReadOnlyFilesystem | std::io::ErrorKind::PermissionDenied
        ) {
            return Ok(());
        }
        return Err(err.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(tmp, pod)?;
    ensure_symlink(Path::new("agent-devbox-pod"), &dir.join("workspace-ctl"))
}

/// Runs the full pod `init` sequence.
pub async fn run_init(cfg: &InitConfig) -> Result<InitSummary> {
    if !is_valid_workspace_id(&cfg.workspace_id) {
        bail!(
            "invalid workspace_id `{}`: expected 8..=24 lowercase alphanumeric chars",
            cfg.workspace_id
        );
    }
    validate_ssh_user(&cfg.ssh_user)?;
    if cfg.ssh_port == 0 {
        bail!("ssh_port must be non-zero");
    }

    let layout = prepare_workspace_layout(&cfg.work_dir, &cfg.skills_dir)?;
    let (sshd_config_path, principals_path, principal) = write_sshd_runtime(
        &cfg.runtime_dir,
        &cfg.workspace_id,
        cfg.generation,
        &cfg.host_key_path,
        &cfg.user_ca_pubkey_path,
        &cfg.ssh_user,
        cfg.ssh_port,
        &layout.home_dir,
    )?;

    stage_helper(&cfg.bin_dir)?;
    // sshd starts sessions with a clean environment. Keep endpoint discovery
    // on the read-only runtime volume, separate from the projected token.
    if let Some(url) = &cfg.api_url {
        write_file_atomic(&cfg.runtime_dir.join("api_url"), url.as_bytes(), 0o644)?;
    }
    let mut installed_skills = Vec::new();
    if !cfg.skills.is_empty() {
        let Some(api_url) = cfg.api_url.as_deref() else {
            bail!("--api-url is required when --skill is specified");
        };
        let token = read_token_file(&cfg.token_file)?;
        let client = build_http_client()?;
        for spec in &cfg.skills {
            fetch_and_install_skill(&client, api_url, &token, spec, &cfg.skills_dir).await?;
            installed_skills.push(spec.id());
        }
    }

    let hydrated = match cfg.api_url.as_deref() {
        Some(api_url) => hydrate_at_init(cfg, api_url, &layout.repo_dir).await,
        None => None,
    };

    Ok(InitSummary {
        repo_dir: layout.repo_dir,
        home_dir: layout.home_dir,
        scratch_dir: layout.scratch_dir,
        agents_skills_link: layout.agents_skills_link,
        sshd_config_path,
        principals_path,
        principal,
        installed_skills,
        hydrated,
    })
}

/// Fills an empty app project from the saved draft. A failure does not stop the pod: the
/// tool server retries when it starts, and `workspace-ctl app hydrate` can be run by hand.
async fn hydrate_at_init(
    cfg: &InitConfig,
    api_url: &str,
    repo_dir: &Path,
) -> Option<HydrateOutcome> {
    if !cfg.token_file.is_file() {
        eprintln!(
            "note: no workspace token at {}; the project is not filled from a saved draft",
            cfg.token_file.display()
        );
        return None;
    }
    let api = match PodApi::new(api_url, &cfg.token_file) {
        Ok(api) => api,
        Err(err) => {
            eprintln!("warning: cannot fill the project: {err:#}");
            return None;
        }
    };
    let ws = AppWorkspace::new(repo_dir, cfg.work_dir.join(".adb"), Some(api));
    match project::hydrate(&ws).await {
        Ok(outcome) => Some(outcome),
        Err(err) => {
            eprintln!(
                "warning: cannot fill the project from the saved draft: {}",
                err.message
            );
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkspaceLayout {
    pub repo_dir: PathBuf,
    pub home_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub agents_dir: PathBuf,
    pub agents_skills_link: PathBuf,
}

/// Creates `/work/repo`, `/work/.home`, `/work/scratch`, `/work/.home/.agents`, and links
/// `/work/.home/.agents/skills` -> `skills_dir` without touching `/work/repo`.
pub fn prepare_workspace_layout(work_dir: &Path, skills_dir: &Path) -> Result<WorkspaceLayout> {
    let repo_dir = work_dir.join("repo");
    let home_dir = work_dir.join(".home");
    let scratch_dir = work_dir.join("scratch");
    let agents_dir = home_dir.join(".agents");
    let agents_skills_link = agents_dir.join("skills");

    fs::create_dir_all(&repo_dir)
        .with_context(|| format!("failed to create {}", repo_dir.display()))?;
    fs::create_dir_all(&agents_dir)
        .with_context(|| format!("failed to create {}", agents_dir.display()))?;
    fs::create_dir_all(&scratch_dir)
        .with_context(|| format!("failed to create {}", scratch_dir.display()))?;
    fs::create_dir_all(skills_dir)
        .with_context(|| format!("failed to create {}", skills_dir.display()))?;

    ensure_symlink(skills_dir, &agents_skills_link)?;

    Ok(WorkspaceLayout {
        repo_dir,
        home_dir,
        scratch_dir,
        agents_dir,
        agents_skills_link,
    })
}

fn ensure_symlink(target: &Path, link_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        if let Ok(meta) = fs::symlink_metadata(link_path) {
            if meta.file_type().is_symlink() {
                let existing = fs::read_link(link_path)
                    .with_context(|| format!("failed to read symlink {}", link_path.display()))?;
                if existing == target {
                    return Ok(());
                }
                fs::remove_file(link_path).with_context(|| {
                    format!("failed to replace symlink {}", link_path.display())
                })?;
            } else {
                bail!(
                    "refusing to replace non-symlink path {} with skills symlink",
                    link_path.display()
                );
            }
        }
        std::os::unix::fs::symlink(target, link_path).with_context(|| {
            format!(
                "failed to symlink {} -> {}",
                link_path.display(),
                target.display()
            )
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link_path);
        bail!("symlinks are only supported on Unix targets")
    }
}

/// Renders the locked-down pod `sshd_config`.
#[allow(clippy::too_many_arguments)]
pub fn render_sshd_config(
    ssh_port: u16,
    host_key_path: &Path,
    user_ca_pubkey_path: &Path,
    principals_path: &Path,
    ssh_user: &str,
    home_dir: &Path,
) -> Result<String> {
    validate_ssh_user(ssh_user)?;
    let host_key = safe_config_path(host_key_path, "host_key_path")?;
    let user_ca = safe_config_path(user_ca_pubkey_path, "user_ca_pubkey_path")?;
    let principals = safe_config_path(principals_path, "principals_path")?;
    let home = safe_config_path(home_dir, "home_dir")?;

    let mut cfg = format!(
        "\
# Generated by agent-devbox-pod init. Do not edit manually.
Port {ssh_port}
HostKey {host_key}
TrustedUserCAKeys {user_ca}
AuthorizedKeysFile none
AllowStreamLocalForwarding no
AuthorizedPrincipalsFile {principals}
AllowTcpForwarding local
PermitOpen 127.0.0.1:* localhost:*
PermitListen none
AllowAgentForwarding no
X11Forwarding no
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
StrictModes no
PidFile none
PermitRootLogin no
PrintMotd no
ClientAliveInterval 30
ClientAliveCountMax 3
AcceptEnv LANG LC_* COLORTERM TERM_PROGRAM
Subsystem sftp internal-sftp
AllowUsers {ssh_user}
"
    );

    if !home.chars().any(char::is_whitespace) {
        cfg.push_str(&format!(
            "SetEnv PATH=/opt/agent-devbox/bin:{home}/.local/bin:/usr/local/bin:/usr/bin:/bin LANG=C.UTF-8 HOME={home} UV_SYSTEM_CERTS=1 SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt NODE_EXTRA_CA_CERTS=/etc/ssl/certs/ca-certificates.crt\n"
        ));
    }

    Ok(cfg)
}

/// Writes `authorized_principals` and `sshd_config` under `runtime_dir`.
#[allow(clippy::too_many_arguments)]
pub fn write_sshd_runtime(
    runtime_dir: &Path,
    workspace_id: &str,
    generation: u64,
    host_key_path: &Path,
    user_ca_pubkey_path: &Path,
    ssh_user: &str,
    ssh_port: u16,
    home_dir: &Path,
) -> Result<(PathBuf, PathBuf, String)> {
    fs::create_dir_all(runtime_dir)
        .with_context(|| format!("failed to create {}", runtime_dir.display()))?;

    let principal = workspace_ssh_principal(workspace_id, generation);
    let principals_path = runtime_dir.join("authorized_principals");
    write_file_atomic(&principals_path, format!("{principal}\n").as_bytes(), 0o644)?;

    let sshd_config = render_sshd_config(
        ssh_port,
        host_key_path,
        user_ca_pubkey_path,
        &principals_path,
        ssh_user,
        home_dir,
    )?;
    let sshd_config_path = runtime_dir.join("sshd_config");
    write_file_atomic(&sshd_config_path, sshd_config.as_bytes(), 0o644)?;

    Ok((sshd_config_path, principals_path, principal))
}

fn validate_ssh_user(user: &str) -> Result<()> {
    if user.is_empty()
        || user.len() > 32
        || !user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        bail!("invalid ssh_user `{user}`");
    }
    Ok(())
}

fn safe_config_path(path: &Path, label: &str) -> Result<String> {
    let s = path
        .to_str()
        .with_context(|| format!("{label} is not valid UTF-8"))?;
    if s.is_empty() || s.chars().any(|c| c.is_control() || c == '"') {
        bail!("{label} contains invalid characters");
    }
    Ok(s.to_string())
}

fn write_file_atomic(path: &Path, contents: &[u8], _mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("path {} has no parent directory", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("path {} has invalid file name", path.display()))?;
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));

    let mut file = File::create(&tmp_path)
        .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync temp file {}", tmp_path.display()))?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(_mode))
            .with_context(|| format!("failed to set permissions on {}", tmp_path.display()))?;
    }

    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

/// Downloads a skill zip archive from `api_url`, verifies its SHA-256 digest before extracting,
/// and extracts entries safely into `<skills_dir>/<name>`.
pub async fn fetch_and_install_skill(
    client: &reqwest::Client,
    api_url: &str,
    bearer_token: &str,
    spec: &SkillInstallSpec,
    skills_dir: &Path,
) -> Result<PathBuf> {
    let base = api_url.trim_end_matches('/');
    let prefix = routes::POD_SKILLS_PREFIX.trim_start_matches('/');
    let url = format!("{base}/{prefix}/{}/{}", spec.namespace, spec.name);

    let resp = client
        .get(&url)
        .bearer_auth(bearer_token)
        .send()
        .await
        .with_context(|| format!("failed to fetch skill `{}` from {url}", spec.id()))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let trimmed = body.chars().take(512).collect::<String>();
        bail!(
            "failed to fetch skill `{}`: HTTP {} {}",
            spec.id(),
            status.as_u16(),
            trimmed
        );
    }

    if let Some(len) = resp.content_length() {
        if len > MAX_SKILL_ARCHIVE_BYTES {
            bail!(
                "skill `{}` archive exceeds size limit ({len} > {MAX_SKILL_ARCHIVE_BYTES})",
                spec.id()
            );
        }
    }

    let bytes = read_response_bytes_bounded(resp, MAX_SKILL_ARCHIVE_BYTES).await?;
    let actual_digest = sha256_prefixed(&bytes);
    if actual_digest != spec.digest {
        bail!(
            "skill `{}` digest mismatch: expected {}, got {actual_digest}",
            spec.id(),
            spec.digest
        );
    }

    let dest_dir = skills_dir.join(&spec.name);
    install_skill_archive_verified(&bytes, &spec.digest, skills_dir, &spec.name)?;
    Ok(dest_dir)
}

async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("error reading response body")? {
        if (out.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            bail!("skill archive exceeds max allowed size ({max_bytes} bytes)");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Verifies `archive_bytes` against `expected_digest`, safely extracts to a staging directory
/// inside `skills_dir`, and moves it into `<skills_dir>/<skill_name>`.
pub fn install_skill_archive_verified(
    archive_bytes: &[u8],
    expected_digest: &str,
    skills_dir: &Path,
    skill_name: &str,
) -> Result<PathBuf> {
    if !is_valid_slug(skill_name) {
        bail!("invalid skill directory name `{skill_name}`");
    }
    if !is_sha256_prefixed(expected_digest) {
        bail!("invalid expected digest `{expected_digest}`");
    }

    let actual_digest = sha256_prefixed(archive_bytes);
    if actual_digest != expected_digest {
        bail!("skill digest mismatch: expected {expected_digest}, got {actual_digest}");
    }

    fs::create_dir_all(skills_dir)
        .with_context(|| format!("failed to create {}", skills_dir.display()))?;

    let staging = skills_dir.join(format!(".staging-{skill_name}-{}", std::process::id()));
    if staging.exists() {
        fs::remove_dir_all(&staging)
            .with_context(|| format!("failed to clean staging dir {}", staging.display()))?;
    }
    fs::create_dir_all(&staging)
        .with_context(|| format!("failed to create staging dir {}", staging.display()))?;

    let extract_result = extract_skill_zip_safely(archive_bytes, &staging);
    if let Err(err) = extract_result {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    let target = skills_dir.join(skill_name);
    if target.exists() {
        fs::remove_dir_all(&target).with_context(|| {
            format!("failed to replace existing skill dir {}", target.display())
        })?;
    }
    // V2 packages wrap a component in skills/<package-id>. Also accept
    // single-skill archives rooted directly at SKILL.md.
    let nested = staging.join("skills").join(skill_name);
    let source = if nested.join("SKILL.md").is_file() {
        &nested
    } else {
        &staging
    };
    if let Err(err) = fs::rename(source, &target) {
        let _ = fs::remove_dir_all(&staging);
        return Err(err).with_context(|| {
            format!(
                "failed to move extracted skill {} -> {}",
                staging.display(),
                target.display()
            )
        });
    }

    if source != &staging {
        fs::remove_dir_all(staging)?;
    }
    Ok(target)
}

/// Extracts a zip archive into `dest_dir`, rejecting path traversal, absolute paths,
/// backslashes, symlinks, and excessive entry counts or sizes.
pub fn extract_skill_zip_safely(archive_bytes: &[u8], dest_dir: &Path) -> Result<()> {
    let reader = Cursor::new(archive_bytes);
    let mut archive = ZipArchive::new(reader).context("invalid zip archive")?;

    if archive.len() > MAX_SKILL_ENTRIES {
        bail!(
            "skill archive contains too many entries ({} > {MAX_SKILL_ENTRIES})",
            archive.len()
        );
    }

    fs::create_dir_all(dest_dir)
        .with_context(|| format!("failed to create {}", dest_dir.display()))?;

    let mut total_bytes: u64 = 0;

    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .with_context(|| format!("failed to read zip entry #{idx}"))?;

        let raw_name = entry.name().to_string();
        if entry.is_symlink() || is_unix_symlink_mode(entry.unix_mode()) {
            bail!("zip archive contains forbidden symlink entry `{raw_name}`");
        }

        let rel_path = validate_zip_entry_path(&raw_name)?;
        if entry.enclosed_name().is_none() {
            bail!("zip archive entry `{raw_name}` failed enclosed_name safety check");
        }

        let out_path = dest_dir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .with_context(|| format!("failed to create dir {}", out_path.display()))?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create parent dir {}", parent.display()))?;
        }

        let declared_size = entry.size();
        if declared_size > MAX_SKILL_ENTRY_BYTES {
            bail!(
                "zip entry `{raw_name}` exceeds max file size ({declared_size} > {MAX_SKILL_ENTRY_BYTES})"
            );
        }

        let mut out_file = File::create(&out_path)
            .with_context(|| format!("failed to create extracted file {}", out_path.display()))?;
        let mut bounded = entry.take(MAX_SKILL_ENTRY_BYTES + 1);
        let written = io::copy(&mut bounded, &mut out_file)
            .with_context(|| format!("failed to extract zip entry `{raw_name}`"))?;
        if written > MAX_SKILL_ENTRY_BYTES {
            bail!("zip entry `{raw_name}` expanded beyond max file size ({MAX_SKILL_ENTRY_BYTES})");
        }
        total_bytes = total_bytes.saturating_add(written);
        if total_bytes > MAX_SKILL_TOTAL_BYTES {
            bail!("zip archive expanded beyond max total size ({MAX_SKILL_TOTAL_BYTES})");
        }

        drop(out_file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = if let Some(mode) = bounded.into_inner().unix_mode() {
                if (mode & 0o111) != 0 {
                    0o755
                } else {
                    0o644
                }
            } else {
                0o644
            };
            fs::set_permissions(&out_path, fs::Permissions::from_mode(perm))
                .with_context(|| format!("failed to set permissions on {}", out_path.display()))?;
        }
    }

    Ok(())
}

fn is_unix_symlink_mode(mode: Option<u32>) -> bool {
    matches!(mode, Some(m) if (m & 0o170000) == 0o120000)
}

fn validate_zip_entry_path(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() {
        bail!("zip archive contains empty entry name");
    }
    if raw.contains('\0') {
        bail!("zip archive entry contains NUL byte");
    }
    if raw.starts_with('/') || raw.starts_with('\\') || raw.contains('\\') {
        bail!("zip archive entry `{raw}` uses forbidden absolute or backslash path");
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        bail!("zip archive entry `{raw}` uses forbidden Windows drive prefix");
    }

    let mut clean = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("zip archive entry `{raw}` escapes destination directory");
            }
        }
    }

    if clean.as_os_str().is_empty() {
        bail!("zip archive entry `{raw}` resolves to empty path");
    }
    Ok(clean)
}

/// Reads a bearer token from a mounted file (never leaked in error messages).
pub fn read_token_file(path: &Path) -> Result<String> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read workspace token file {}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("workspace token file {} is empty", path.display());
    }
    Ok(trimmed.to_string())
}

pub fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("failed to build HTTP client")
}

/// Action supported by the in-pod `workspace-ctl` helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceCtlAction {
    Status,
    Extend { minutes: Option<u32> },
    Stop,
}

/// Outcome of calling the pod API from `workspace-ctl`.
#[derive(Debug, Clone)]
pub struct WorkspaceCtlOutcome {
    pub exit_code: ExitCode,
    pub raw_json: Value,
    pub workspace: Option<WorkspaceView>,
    pub error: Option<ErrorBody>,
}

/// Executes a `workspace-ctl` action against `api_url` using the token read from `token_file`.
pub async fn run_workspace_ctl(
    api_url: &str,
    token_file: &Path,
    action: WorkspaceCtlAction,
) -> Result<WorkspaceCtlOutcome> {
    run_workspace_ctl_in(api_url, token_file, action, Path::new(PROJECT_ROOT)).await
}

/// For an app workspace, the stop carries the project's tree digest at this moment so the
/// server can tell whether the disk matches the saved draft. `None` for a standalone
/// workspace, whose stop request is unchanged.
async fn app_stop_body(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    project_root: &Path,
) -> Option<PodStopRequest> {
    let resp = client
        .get(format!("{base}{}", app_routes::POD_APP))
        .bearer_auth(token)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let root = project_root.to_path_buf();
    match tokio::task::spawn_blocking(move || project::project_tree_digest(&root)).await {
        Ok(Ok(digest)) => Some(PodStopRequest {
            tree_digest: Some(digest),
        }),
        Ok(Err(err)) => {
            eprintln!("warning: cannot read the project ({err}); the disk will be held");
            Some(PodStopRequest::default())
        }
        Err(err) => {
            eprintln!("warning: cannot read the project ({err}); the disk will be held");
            Some(PodStopRequest::default())
        }
    }
}

/// [`run_workspace_ctl`] for a project at `project_root`.
pub async fn run_workspace_ctl_in(
    api_url: &str,
    token_file: &Path,
    action: WorkspaceCtlAction,
    project_root: &Path,
) -> Result<WorkspaceCtlOutcome> {
    let token = read_token_file(token_file)?;
    let client = build_http_client()?;
    let base = api_url.trim_end_matches('/');

    let resp = match action {
        WorkspaceCtlAction::Status => client
            .get(format!("{base}{}", routes::POD_STATUS))
            .bearer_auth(&token)
            .send()
            .await
            .context("failed to call pod status endpoint")?,
        WorkspaceCtlAction::Extend { minutes } => client
            .post(format!("{base}{}", routes::POD_EXTEND))
            .bearer_auth(&token)
            .json(&WorkspaceExtendRequest { minutes })
            .send()
            .await
            .context("failed to call pod extend endpoint")?,
        WorkspaceCtlAction::Stop => {
            let mut req = client
                .post(format!("{base}{}", routes::POD_STOP))
                .bearer_auth(&token);
            if let Some(body) = app_stop_body(&client, base, &token, project_root).await {
                req = req.json(&body);
            }
            req.send()
                .await
                .context("failed to call pod stop endpoint")?
        }
    };

    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();

    let mut parsed_value: Value = serde_json::from_str(&body_text).unwrap_or_else(|_| {
        let code = http_status_to_error_code(status.as_u16());
        let env: Envelope<Value> = Envelope::err(
            code,
            format!("unexpected response from API (HTTP {})", status.as_u16()),
        );
        serde_json::to_value(env).unwrap_or(Value::Null)
    });
    redact_json(&mut parsed_value);

    if let Ok(env) = serde_json::from_value::<Envelope<WorkspaceView>>(parsed_value.clone()) {
        return Ok(match env {
            Envelope::Ok { ok: true, data } => WorkspaceCtlOutcome {
                exit_code: ExitCode::Ok,
                raw_json: parsed_value,
                workspace: Some(data),
                error: None,
            },
            Envelope::Err { error, .. } => WorkspaceCtlOutcome {
                exit_code: error.code.exit_code(),
                raw_json: parsed_value,
                workspace: None,
                error: Some(error),
            },
            Envelope::Ok { ok: false, .. } => WorkspaceCtlOutcome {
                exit_code: ExitCode::Internal,
                raw_json: parsed_value,
                workspace: None,
                error: Some(ErrorBody {
                    code: ErrorCode::Internal,
                    message: "server returned ok=false without error details".to_string(),
                    hint: None,
                    details: None,
                }),
            },
        });
    }

    if status.is_success() {
        Ok(WorkspaceCtlOutcome {
            exit_code: ExitCode::Ok,
            raw_json: parsed_value,
            workspace: None,
            error: None,
        })
    } else {
        let code = http_status_to_error_code(status.as_u16());
        let fallback_error = ErrorBody {
            code,
            message: format!("API request failed (HTTP {})", status.as_u16()),
            hint: None,
            details: None,
        };
        Ok(WorkspaceCtlOutcome {
            exit_code: code.exit_code(),
            raw_json: parsed_value,
            workspace: None,
            error: Some(fallback_error),
        })
    }
}

pub(crate) fn http_status_to_error_code(status: u16) -> ErrorCode {
    match status {
        400 => ErrorCode::InvalidInput,
        401 => ErrorCode::Unauthorized,
        403 => ErrorCode::AccessDenied,
        404 => ErrorCode::NotFound,
        409 => ErrorCode::Conflict,
        412 => ErrorCode::SetupRequired,
        429 => ErrorCode::QuotaExceeded,
        503 => ErrorCode::DirectoryUnavailable,
        504 => ErrorCode::Timeout,
        _ => ErrorCode::Internal,
    }
}

/// Formats a concise human-readable summary for `workspace-ctl` when `--json` is not set.
pub fn format_workspace_summary(ws: &WorkspaceView) -> String {
    let stop_at = ws
        .stop_at
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "none".to_string());
    let hard_end = ws
        .hard_end
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "none".to_string());
    format!(
        "Workspace: {} ({})\nEnv:       {}\nState:     {:?} (desired: {:?})\nStop at:   {}\nHard end:  {}\n",
        ws.name, ws.id, ws.env_id, ws.status, ws.desired_state, stop_at, hard_end
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use agent_devbox_protocol::{
        Catalog, WorkspaceDesiredState, WorkspaceRuntimeStatus, WorkspaceView,
    };
    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    fn make_zip(entries: &[(&str, &[u8], Option<u32>)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            for (name, data, mode) in entries {
                let mut opts =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
                if let Some(m) = mode {
                    opts = opts.unix_permissions(*m);
                }
                if name.ends_with('/') {
                    zip.add_directory(*name, opts).unwrap();
                } else {
                    zip.start_file(*name, opts).unwrap();
                    zip.write_all(data).unwrap();
                }
            }
            zip.finish().unwrap();
        }
        buf
    }

    fn sample_workspace(id: &str, name: &str) -> WorkspaceView {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": name,
            "env_id": "fi/python-data",
            "namespace": "adb-sbu-fi",
            "owner_id": "11111111-1111-1111-1111-111111111111",
            "owner_upn": "dev@contoso.com",
            "pinned_digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "catalog_digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "image_drift": false,
            "generation": 2,
            "desired_state": "running",
            "status": "running",
            "host_alias": format!("adb-{id}"),
            "host_public_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey",
            "ssh_principal": workspace_ssh_principal(id, 2),
            "started_at": "2026-12-19T12:00:00Z",
            "stop_at": "2026-12-19T14:00:00Z",
            "hard_end": "2026-12-19T20:00:00Z",
            "created_at": "2026-12-19T12:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn workspace_layout_and_symlink_created_without_polluting_repo() {
        let tmp = TempDir::new().unwrap();
        let work_dir = tmp.path().join("work");
        let skills_dir = tmp.path().join("skills");

        let layout = prepare_workspace_layout(&work_dir, &skills_dir).unwrap();
        assert!(layout.repo_dir.is_dir());
        assert!(layout.home_dir.is_dir());
        assert!(layout.scratch_dir.is_dir());
        assert!(layout.agents_dir.is_dir());
        assert_eq!(fs::read_dir(&layout.repo_dir).unwrap().count(), 0);

        #[cfg(unix)]
        {
            let target = fs::read_link(&layout.agents_skills_link).unwrap();
            assert_eq!(target, skills_dir);
        }

        // Calling a second time is idempotent.
        prepare_workspace_layout(&work_dir, &skills_dir).unwrap();
    }

    #[test]
    fn helper_is_executable_and_link_is_relative() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        stage_helper(tmp.path()).unwrap();
        stage_helper(tmp.path()).unwrap();
        let link = tmp.path().join("workspace-ctl");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("agent-devbox-pod"));
        assert_eq!(
            fs::metadata(link).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn sshd_config_and_principals_enforce_lockdown() {
        let tmp = TempDir::new().unwrap();
        let runtime_dir = tmp.path().join("runtime");
        let host_key = tmp.path().join("runtime/ssh_host_ed25519_key");
        let ca_pub = tmp.path().join("runtime/user_ca.pub");
        let home_dir = tmp.path().join("work/.home");

        let (cfg_path, principals_path, principal) = write_sshd_runtime(
            &runtime_dir,
            "01j9x7k2ab",
            7,
            &host_key,
            &ca_pub,
            "dev",
            2222,
            &home_dir,
        )
        .unwrap();

        assert_eq!(principal, "ws-01j9x7k2ab-g7");
        let principals_content = fs::read_to_string(&principals_path).unwrap();
        assert_eq!(principals_content, "ws-01j9x7k2ab-g7\n");

        let cfg = fs::read_to_string(&cfg_path).unwrap();
        let expected_lines = [
            "Port 2222",
            "AllowTcpForwarding local",
            "PermitOpen 127.0.0.1:* localhost:*",
            "PermitListen none",
            "AllowAgentForwarding no",
            "X11Forwarding no",
            "PasswordAuthentication no",
            "KbdInteractiveAuthentication no",
            "UsePAM no",
            "StrictModes no",
            "PidFile none",
            "Subsystem sftp internal-sftp",
            "AllowUsers dev",
        ];
        for line in expected_lines {
            assert!(
                cfg.lines().any(|l| l == line),
                "missing directive `{line}` in:\n{cfg}"
            );
        }
        assert!(cfg.contains(&format!("HostKey {}", host_key.display())));
        assert!(cfg.contains(&format!("TrustedUserCAKeys {}", ca_pub.display())));
        assert!(cfg.contains(&format!(
            "AuthorizedPrincipalsFile {}",
            principals_path.display()
        )));
    }

    #[test]
    fn skill_extraction_rejects_traversal_and_symlinks() {
        let tmp = TempDir::new().unwrap();

        let slip_zip = make_zip(&[("../evil.txt", b"pwned", Some(0o100644))]);
        let err = extract_skill_zip_safely(&slip_zip, tmp.path()).unwrap_err();
        assert!(err.to_string().contains("escapes destination"));

        let abs_zip = make_zip(&[("/etc/passwd", b"nope", Some(0o100644))]);
        let err = extract_skill_zip_safely(&abs_zip, tmp.path()).unwrap_err();
        assert!(err.to_string().contains("absolute"));

        let mut symlink_buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut symlink_buf));
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            zip.add_symlink("link", "/etc/passwd", opts).unwrap();
            zip.finish().unwrap();
        }
        let err = extract_skill_zip_safely(&symlink_buf, tmp.path()).unwrap_err();
        assert!(err.to_string().contains("symlink"));

        let ok_zip = make_zip(&[
            ("SKILL.md", b"# Hello\n", Some(0o100644)),
            ("scripts/", b"", Some(0o040755)),
            ("scripts/run.sh", b"#!/bin/sh\necho ok\n", Some(0o100755)),
        ]);
        let digest = sha256_prefixed(&ok_zip);
        let skills_dir = tmp.path().join("skills");
        let installed =
            install_skill_archive_verified(&ok_zip, &digest, &skills_dir, "demo-skill").unwrap();
        assert_eq!(
            fs::read_to_string(installed.join("SKILL.md")).unwrap(),
            "# Hello\n"
        );
        assert!(installed.join("scripts/run.sh").is_file());
    }

    #[derive(Clone)]
    struct MockState {
        expected_token: String,
        skill_zip: Vec<u8>,
        extend_minutes: Arc<Mutex<Option<Option<u32>>>>,
        stopped: Arc<Mutex<bool>>,
    }

    async fn mock_skill_handler(
        State(state): State<MockState>,
        headers: HeaderMap,
        AxumPath((ns, name)): AxumPath<(String, String)>,
    ) -> (StatusCode, Bytes) {
        let auth = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if auth != format!("Bearer {}", state.expected_token) {
            return (
                StatusCode::UNAUTHORIZED,
                Bytes::from_static(b"unauthorized"),
            );
        }
        if ns == "official" && name == "agent-devbox-workspace" {
            (StatusCode::OK, Bytes::from(state.skill_zip))
        } else {
            (StatusCode::NOT_FOUND, Bytes::from_static(b"not found"))
        }
    }

    async fn mock_status_handler(
        State(state): State<MockState>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Envelope<WorkspaceView>>) {
        if headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some(&format!("Bearer {}", state.expected_token))
        {
            return (
                StatusCode::UNAUTHORIZED,
                Json(Envelope::err(ErrorCode::Unauthorized, "bad token")),
            );
        }
        (
            StatusCode::OK,
            Json(Envelope::ok(sample_workspace("01j9x7k2ab", "bonds"))),
        )
    }

    async fn mock_extend_handler(
        State(state): State<MockState>,
        headers: HeaderMap,
        Json(req): Json<WorkspaceExtendRequest>,
    ) -> (StatusCode, Json<Envelope<WorkspaceView>>) {
        if headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some(&format!("Bearer {}", state.expected_token))
        {
            return (
                StatusCode::UNAUTHORIZED,
                Json(Envelope::err(ErrorCode::Unauthorized, "bad token")),
            );
        }
        *state.extend_minutes.lock().unwrap() = Some(req.minutes);
        let ws = sample_workspace("01j9x7k2ab", "bonds");
        (StatusCode::OK, Json(Envelope::ok(ws)))
    }

    async fn mock_stop_handler(
        State(state): State<MockState>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Envelope<WorkspaceView>>) {
        if headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some(&format!("Bearer {}", state.expected_token))
        {
            return (
                StatusCode::UNAUTHORIZED,
                Json(Envelope::err(ErrorCode::Unauthorized, "bad token")),
            );
        }
        *state.stopped.lock().unwrap() = true;
        let mut ws = sample_workspace("01j9x7k2ab", "bonds");
        ws.desired_state = WorkspaceDesiredState::Stopped;
        ws.status = WorkspaceRuntimeStatus::Stopping;
        (StatusCode::OK, Json(Envelope::ok(ws)))
    }

    async fn spawn_mock_server(state: MockState) -> String {
        let app = Router::new()
            .route("/api/v1/pod/skills/{ns}/{name}", get(mock_skill_handler))
            .route(routes::POD_STATUS, get(mock_status_handler))
            .route(routes::POD_EXTEND, post(mock_extend_handler))
            .route(routes::POD_STOP, post(mock_stop_handler))
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn init_fetches_verifies_skill_and_rejects_bad_digest() {
        let valid_zip = make_zip(&[("SKILL.md", b"# Workspace Skill\n", Some(0o100644))]);
        let valid_digest = sha256_prefixed(&valid_zip);
        let state = MockState {
            expected_token: "pod-secret-token-123".to_string(),
            skill_zip: valid_zip,
            extend_minutes: Arc::new(Mutex::new(None)),
            stopped: Arc::new(Mutex::new(false)),
        };
        let api_url = spawn_mock_server(state).await;

        let tmp = TempDir::new().unwrap();
        let token_file = tmp.path().join("token");
        fs::write(&token_file, "pod-secret-token-123\n").unwrap();
        let skills_dir = tmp.path().join("skills");
        let client = build_http_client().unwrap();

        let bad_spec = SkillInstallSpec::parse(
            "official/agent-devbox-workspace=sha256:0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        let err = fetch_and_install_skill(
            &client,
            &api_url,
            "pod-secret-token-123",
            &bad_spec,
            &skills_dir,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("digest mismatch"));
        assert!(!skills_dir.join("agent-devbox-workspace").exists());

        let good_spec =
            SkillInstallSpec::parse(&format!("official/agent-devbox-workspace={valid_digest}"))
                .unwrap();
        let installed = fetch_and_install_skill(
            &client,
            &api_url,
            "pod-secret-token-123",
            &good_spec,
            &skills_dir,
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(installed.join("SKILL.md")).unwrap(),
            "# Workspace Skill\n"
        );
    }

    #[tokio::test]
    async fn workspace_ctl_status_extend_stop_against_mock_server() {
        let extend_minutes = Arc::new(Mutex::new(None));
        let stopped = Arc::new(Mutex::new(false));
        let state = MockState {
            expected_token: "pod-secret-token-456".to_string(),
            skill_zip: Vec::new(),
            extend_minutes: Arc::clone(&extend_minutes),
            stopped: Arc::clone(&stopped),
        };
        let api_url = spawn_mock_server(state).await;

        let tmp = TempDir::new().unwrap();
        let token_file = tmp.path().join("token");
        fs::write(&token_file, "pod-secret-token-456\n").unwrap();

        let status_out = run_workspace_ctl(&api_url, &token_file, WorkspaceCtlAction::Status)
            .await
            .unwrap();
        assert_eq!(status_out.exit_code, ExitCode::Ok);
        assert_eq!(status_out.workspace.as_ref().unwrap().name, "bonds");

        let extend_out = run_workspace_ctl(
            &api_url,
            &token_file,
            WorkspaceCtlAction::Extend { minutes: Some(180) },
        )
        .await
        .unwrap();
        assert_eq!(extend_out.exit_code, ExitCode::Ok);
        assert_eq!(*extend_minutes.lock().unwrap(), Some(Some(180)));

        let stop_out = run_workspace_ctl(&api_url, &token_file, WorkspaceCtlAction::Stop)
            .await
            .unwrap();
        assert_eq!(stop_out.exit_code, ExitCode::Ok);
        assert!(*stopped.lock().unwrap());
        assert_eq!(
            stop_out.workspace.as_ref().unwrap().status,
            WorkspaceRuntimeStatus::Stopping
        );
    }

    #[tokio::test]
    async fn stop_reports_the_tree_digest_only_for_an_app_workspace() {
        use crate::test_support::{app_context, snapshot, spawn_api, Fixture, MockApi, TOKEN};

        let draft = snapshot("c1", &[("README.md", b"# hi\n", false)]);
        let state = MockApi::new(Some(app_context(&draft, &[])), draft.clone());
        let url = spawn_api(state.clone()).await;
        let fx = Fixture::new(Some(&url));
        project::hydrate(&fx.ws).await.unwrap();
        let token_file = fx.tmp.path().join("token");
        fs::write(&token_file, TOKEN).unwrap();

        let out = run_workspace_ctl_in(&url, &token_file, WorkspaceCtlAction::Stop, fx.root())
            .await
            .unwrap();
        assert_eq!(out.exit_code, ExitCode::Ok);
        fx.write("README.md", b"# edited\n");
        run_workspace_ctl_in(&url, &token_file, WorkspaceCtlAction::Stop, fx.root())
            .await
            .unwrap();
        state.lock().unwrap().app = None;
        run_workspace_ctl_in(&url, &token_file, WorkspaceCtlAction::Stop, fx.root())
            .await
            .unwrap();

        let stops = state.lock().unwrap().stops.clone();
        assert_eq!(stops.len(), 3);
        assert_eq!(
            stops[0].as_ref().unwrap().tree_digest.as_deref(),
            Some(draft.tree_digest.as_str())
        );
        let edited = stops[1].as_ref().unwrap().tree_digest.clone().unwrap();
        assert_ne!(edited, draft.tree_digest);
        assert_eq!(edited, project::project_tree_digest(fx.root()).unwrap());
        assert_eq!(stops[2], None, "a standalone stop sends no body");
    }

    #[tokio::test]
    async fn a_stop_after_a_partial_save_reports_the_disk_not_the_draft() {
        use agent_devbox_protocol::{limits, ToolResult};

        use crate::test_support::{app_context, snapshot, spawn_api, Fixture, MockApi, TOKEN};

        let draft = snapshot("c1", &[("README.md", b"# hi\n", false)]);
        let state = MockApi::new(Some(app_context(&draft, &[])), draft);
        let url = spawn_api(state.clone()).await;
        let fx = Fixture::new(Some(&url));
        project::hydrate(&fx.ws).await.unwrap();
        fx.write("README.md", b"# v2\n");
        fx.write(
            "data/big.json",
            &vec![b'x'; limits::MAX_SAVE_FILE_BYTES + 1],
        );
        let Ok(ToolResult::Saved(saved)) = project::save(&fx.ws, "r1", None).await else {
            panic!()
        };
        assert_eq!(fx.ws.load_base().unwrap().unwrap().commit, saved.commit);

        let token_file = fx.tmp.path().join("token");
        fs::write(&token_file, TOKEN).unwrap();
        run_workspace_ctl_in(&url, &token_file, WorkspaceCtlAction::Stop, fx.root())
            .await
            .unwrap();
        let stops = state.lock().unwrap().stops.clone();
        let reported = stops[0].as_ref().unwrap().tree_digest.clone().unwrap();
        assert_eq!(reported, project::project_tree_digest(fx.root()).unwrap());
        assert_ne!(reported, saved.tree_digest, "the disk counts as dirty");
    }

    #[test]
    fn repo_catalog_validates_cleanly() {
        let catalog_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/envs.toml");
        let raw = fs::read_to_string(&catalog_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", catalog_path.display()));
        let catalog = Catalog::from_toml_str(&raw).expect("catalog/envs.toml must be valid");
        assert!(catalog.get("fi/python-data").is_some());
        assert!(catalog.get("risk/legacy-analytics").is_some());
    }
}
