use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_devbox_protocol::ErrorCode;
use ssh_key::{Algorithm, Certificate, LineEnding, PrivateKey};
use tempfile::NamedTempFile;

use crate::args::EditorChoice;
use crate::config::{
    parse_host_alias, ssh_cert_path, ssh_certs_dir, ssh_config_path, ssh_dir, ssh_known_hosts_path,
    ssh_private_key_path, ssh_public_key_path,
};
use crate::error::{CliError, CliResult};

/// Minimum remaining certificate validity (seconds) to skip refresh.
pub const CERT_MIN_REMAINING_SECS: u64 = 60;

/// Ensures a directory exists with owner-only permissions (`0700` on Unix, ACL via `icacls` on Windows).
pub fn ensure_private_dir(dir: &Path) -> CliResult<()> {
    fs::create_dir_all(dir).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to create directory `{}`: {e}", dir.display()),
        )
    })?;
    set_owner_only_permissions(dir, true)
}

/// Atomically writes `bytes` to `dest` with owner-only permissions (`0600` on Unix, ACL via `icacls` on Windows).
pub fn write_private_file_atomic(dest: &Path, bytes: &[u8]) -> CliResult<()> {
    let parent = dest.parent().ok_or_else(|| {
        CliError::new(
            ErrorCode::Internal,
            format!(
                "destination path `{}` has no parent directory",
                dest.display()
            ),
        )
    })?;
    // An overridden user config may live in an existing shared directory.
    if !parent.is_dir() {
        ensure_private_dir(parent)?;
    }

    let mut tmp = NamedTempFile::new_in(parent).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to create temp file in `{}`: {e}", parent.display()),
        )
    })?;

    // On Unix, restrict permissions on the temp file before writing sensitive content.
    set_owner_only_permissions(tmp.path(), false)?;

    tmp.write_all(bytes).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to write temp file for `{}`: {e}", dest.display()),
        )
    })?;
    tmp.as_file().sync_all().map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to sync temp file for `{}`: {e}", dest.display()),
        )
    })?;

    tmp.persist(dest).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!(
                "failed to rename temp file to `{}`: {}",
                dest.display(),
                e.error
            ),
        )
    })?;

    #[cfg(windows)]
    set_owner_only_permissions(dest, false)?;

    Ok(())
}

#[cfg(unix)]
fn set_owner_only_permissions(path: &Path, is_dir: bool) -> CliResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if is_dir { 0o700 } else { 0o600 };
    let perms = fs::Permissions::from_mode(mode);
    fs::set_permissions(path, perms).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to set mode {:o} on `{}`: {e}", mode, path.display()),
        )
    })
}

#[cfg(windows)]
fn set_owner_only_permissions(path: &Path, is_dir: bool) -> CliResult<()> {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .map_err(|_| {
            CliError::new(
                ErrorCode::SetupRequired,
                "USERNAME env var missing; cannot apply owner-only ACL via icacls",
            )
        })?;
    let principal = match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.trim().is_empty() => format!("{domain}\\{user}"),
        _ => user,
    };
    let grant = if is_dir {
        format!("{principal}:(OI)(CI)F")
    } else {
        format!("{principal}:F")
    };
    let output = std::process::Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(grant)
        .output()
        .map_err(|e| {
            CliError::new(
                ErrorCode::Internal,
                format!("failed to run icacls on `{}`: {e}", path.display()),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CliError::new(
            ErrorCode::Internal,
            format!("icacls failed for `{}`: {}", path.display(), stderr.trim()),
        ));
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn set_owner_only_permissions(_path: &Path, _is_dir: bool) -> CliResult<()> {
    Ok(())
}

/// Ensures an ed25519 SSH keypair exists under `<state_dir>/ssh/` and returns the OpenSSH public key line.
pub fn ensure_keypair(state_dir: &Path) -> CliResult<String> {
    ensure_private_dir(&ssh_dir(state_dir))?;
    ensure_private_dir(&ssh_certs_dir(state_dir))?;

    let priv_path = ssh_private_key_path(state_dir);
    let pub_path = ssh_public_key_path(state_dir);

    if priv_path.exists() {
        if pub_path.exists() {
            let pub_text = fs::read_to_string(&pub_path).map_err(|e| {
                CliError::new(
                    ErrorCode::Internal,
                    format!("failed to read `{}`: {e}", pub_path.display()),
                )
            })?;
            let trimmed = pub_text.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
        let priv_text = fs::read_to_string(&priv_path).map_err(|e| {
            CliError::new(
                ErrorCode::Internal,
                format!("failed to read `{}`: {e}", priv_path.display()),
            )
        })?;
        let key = PrivateKey::from_openssh(&priv_text).map_err(|e| {
            CliError::new(
                ErrorCode::SetupRequired,
                format!("invalid private key at `{}`: {e}", priv_path.display()),
            )
        })?;
        let pub_line = key.public_key().to_openssh().map_err(|e| {
            CliError::new(
                ErrorCode::Internal,
                format!("failed to format public key: {e}"),
            )
        })?;
        write_private_file_atomic(&pub_path, format!("{pub_line}\n").as_bytes())?;
        return Ok(pub_line);
    }

    let key = PrivateKey::random(&mut rand::rngs::OsRng, Algorithm::Ed25519).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to generate ed25519 keypair: {e}"),
        )
    })?;
    let priv_pem = key.to_openssh(LineEnding::LF).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to encode private key: {e}"),
        )
    })?;
    let pub_line = key.public_key().to_openssh().map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to encode public key: {e}"),
        )
    })?;

    write_private_file_atomic(&priv_path, priv_pem.as_bytes())?;
    write_private_file_atomic(&pub_path, format!("{pub_line}\n").as_bytes())?;
    Ok(pub_line)
}

/// Returns `true` if `cert_openssh` parses as a valid OpenSSH certificate whose validity
/// window covers `now` and has strictly more than `min_remaining_secs` left.
pub fn is_cert_fresh_at(cert_openssh: &str, now_unix_secs: u64, min_remaining_secs: u64) -> bool {
    let Ok(cert) = Certificate::from_openssh(cert_openssh.trim()) else {
        return false;
    };
    let valid_after = cert.valid_after();
    let valid_before = cert.valid_before();
    valid_after <= now_unix_secs && valid_before > now_unix_secs.saturating_add(min_remaining_secs)
}

/// Checks whether the cached certificate file for `host_alias` is still fresh.
pub fn is_cached_cert_fresh(state_dir: &Path, host_alias: &str, min_remaining_secs: u64) -> bool {
    let path = ssh_cert_path(state_dir, host_alias);
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    is_cert_fresh_at(&contents, now, min_remaining_secs)
}

/// Atomically writes a signed OpenSSH user certificate to `<state_dir>/ssh/certs/<alias>-cert.pub`.
pub fn write_cert_atomic(
    state_dir: &Path,
    host_alias: &str,
    certificate: &str,
) -> CliResult<PathBuf> {
    parse_host_alias(host_alias)?;
    let path = ssh_cert_path(state_dir, host_alias);
    let line = format!("{}\n", certificate.trim());
    write_private_file_atomic(&path, line.as_bytes())?;
    Ok(path)
}

/// Updates `<state_dir>/ssh/known_hosts` with the exact pinned host public key for `host_alias`.
pub fn upsert_known_hosts(
    state_dir: &Path,
    host_alias: &str,
    host_public_key: &str,
) -> CliResult<PathBuf> {
    parse_host_alias(host_alias)?;
    let key = host_public_key.trim();
    if key.is_empty() || key.contains('\n') || key.contains('\r') {
        return Err(CliError::new(
            ErrorCode::Internal,
            "server returned an invalid host public key",
        ));
    }

    let path = ssh_known_hosts_path(state_dir);
    let prefix = format!("{host_alias} ");
    let mut lines: Vec<String> = if path.exists() {
        fs::read_to_string(&path)
            .map_err(|e| {
                CliError::new(
                    ErrorCode::Internal,
                    format!("failed to read `{}`: {e}", path.display()),
                )
            })?
            .lines()
            .filter(|l| !l.starts_with(&prefix) && !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect()
    } else {
        Vec::new()
    };
    lines.push(format!("{host_alias} {key}"));
    let mut out = lines.join("\n");
    out.push('\n');
    write_private_file_atomic(&path, out.as_bytes())?;
    Ok(path)
}

fn normalize_ssh_path(path: &Path) -> CliResult<String> {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.contains('\n') || s.contains('\r') {
        return Err(CliError::new(
            ErrorCode::InvalidInput,
            format!("path contains invalid newline characters: `{s}`"),
        ));
    }
    Ok(s)
}

/// Keep Include global, even if an earlier manual installation was under a Host block.
pub fn ensure_user_ssh_include(user: &Path, managed: &Path) -> CliResult<()> {
    let io_err = |e: std::io::Error| {
        CliError::new(
            ErrorCode::SetupRequired,
            format!("cannot update {}: {e}", user.display()),
        )
    };
    let user = std::path::absolute(user).map_err(io_err)?;
    let managed = std::path::absolute(managed).map_err(io_err)?;
    if user == managed || fs::symlink_metadata(&user).is_ok_and(|m| !m.is_file()) {
        return Err(CliError::new(
            ErrorCode::InvalidInput,
            "refusing to replace managed config or symlink; use --no-ssh-include",
        ));
    }
    let path = normalize_ssh_path(&managed)?;
    if path.contains(['"', '*', '?', '[', '%', '$']) {
        return Err(CliError::new(
            ErrorCode::InvalidInput,
            "unsafe SSH Include path",
        ));
    }
    let original = match fs::read(&user) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(io_err(e)),
    };
    let include = format!("Include \"{path}\"");
    let mut out = format!("{include}\n").into_bytes();
    for line in original.split_inclusive(|b| *b == b'\n') {
        if line.trim_ascii() != include.as_bytes() {
            out.extend_from_slice(line);
        }
    }
    if out != original {
        write_private_file_atomic(&user, &out)?;
    }
    Ok(())
}

#[test]
fn include_is_global_atomic_and_repeatable() {
    let tmp = tempfile::tempdir().unwrap();
    let user = tmp.path().join(".ssh/config");
    let managed = tmp.path().join("agent devbox/config");
    let include = format!("Include \"{}\"\n", normalize_ssh_path(&managed).unwrap());
    for content in ["", "Host legacy\r\n  User dev\r\nMatch all\r\n"] {
        if !content.is_empty() {
            fs::write(&user, format!("{content}{include}")).unwrap();
        }
        for _ in 0..2 {
            ensure_user_ssh_include(&user, &managed).unwrap();
            assert_eq!(
                fs::read_to_string(&user).unwrap(),
                format!("{include}{content}")
            );
        }
    }
}

fn escape_exec_arg(s: &str) -> String {
    s.replace('"', "\\\"")
}

/// Renders the exact OpenSSH config stanza for a single `adb-<workspace_id>` alias.
/// Uses synchronous `Match host adb-<id> exec ...` for certificate refresh and never
/// interpolates raw `%n`.
pub fn render_ssh_config_stanza(
    host_alias: &str,
    exe_path: &Path,
    identity_path: &Path,
    cert_path: &Path,
    known_hosts_path: &Path,
) -> CliResult<String> {
    parse_host_alias(host_alias)?;
    let exe = normalize_ssh_path(exe_path)?;
    // Inbox Windows OpenSSH 9.5 misparses escaped inner quotes in Match exec.
    // Avoid the second layer for shell-safe installation paths.
    if exe.contains(['"', '$', '`', '%']) {
        return Err(CliError::new(
            ErrorCode::InvalidInput,
            "unsafe SSH executable path",
        ));
    }
    let exe_exec = if exe
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/:._-".contains(c))
    {
        exe.clone()
    } else {
        escape_exec_arg(&format!("\"{exe}\""))
    };
    let identity = normalize_ssh_path(identity_path)?;
    let cert = normalize_ssh_path(cert_path)?;
    let known_hosts = normalize_ssh_path(known_hosts_path)?;

    Ok(format!(
        "# BEGIN agent-devbox {host_alias}\n\
Match host {host_alias} exec \"{exe_exec} ssh-cert {host_alias}\"\n\
Host {host_alias}\n\
  User dev\n\
  IdentityFile \"{identity}\"\n\
  CertificateFile \"{cert}\"\n\
  IdentitiesOnly yes\n\
  StrictHostKeyChecking yes\n\
  UserKnownHostsFile \"{known_hosts}\"\n\
  ServerAliveInterval 30\n\
  ServerAliveCountMax 3\n\
  ProxyCommand \"{exe}\" ssh-proxy {host_alias}\n\
# END agent-devbox {host_alias}\n"
    ))
}

/// Writes or replaces the stanza for `host_alias` in `<state_dir>/ssh/config`.
pub fn upsert_ssh_config(
    state_dir: &Path,
    host_alias: &str,
    exe_path: &Path,
) -> CliResult<PathBuf> {
    let config_path = ssh_config_path(state_dir);
    let stanza = render_ssh_config_stanza(
        host_alias,
        exe_path,
        &ssh_private_key_path(state_dir),
        &ssh_cert_path(state_dir, host_alias),
        &ssh_known_hosts_path(state_dir),
    )?;

    let begin_marker = format!("# BEGIN agent-devbox {host_alias}");
    let end_marker = format!("# END agent-devbox {host_alias}");

    let existing = if config_path.exists() {
        fs::read_to_string(&config_path).map_err(|e| {
            CliError::new(
                ErrorCode::Internal,
                format!("failed to read `{}`: {e}", config_path.display()),
            )
        })?
    } else {
        String::new()
    };

    let mut kept = Vec::new();
    let mut skipping = false;
    for line in existing.lines() {
        if line.trim() == begin_marker {
            skipping = true;
            continue;
        }
        if line.trim() == end_marker {
            skipping = false;
            continue;
        }
        if !skipping {
            kept.push(line);
        }
    }

    let mut out = kept.join("\n");
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(&stanza);

    write_private_file_atomic(&config_path, out.as_bytes())?;
    Ok(config_path)
}

/// Formats the `ssh -F <config> <alias>` command line.
pub fn format_ssh_command(config_path: &Path, host_alias: &str) -> String {
    let cfg = config_path.to_string_lossy().replace('\\', "/");
    format!("ssh -F \"{cfg}\" {host_alias}")
}

/// Launches Cursor or VS Code against Remote-SSH `adb-<id>` at `/work/repo`.
pub fn launch_editor(editor: EditorChoice, host_alias: &str) -> CliResult<()> {
    let bin = match editor {
        EditorChoice::Cursor => "cursor",
        EditorChoice::Code => "code",
        EditorChoice::Ssh | EditorChoice::None => return Ok(()),
    };
    let remote = format!("ssh-remote+{host_alias}");
    std::process::Command::new(bin)
        .arg("--remote")
        .arg(remote)
        .arg("/work/repo")
        .spawn()
        .map_err(|e| {
            CliError::with_hint(
                ErrorCode::SetupRequired,
                format!("failed to launch `{bin}`: {e}"),
                format!("Ensure `{bin}` is on PATH or re-run with --editor ssh / --no-launch."),
            )
        })?;
    Ok(())
}

/// Checks POSIX/existence metadata for `<state_dir>/ssh`.
pub fn check_ssh_dir_permissions(state_dir: &Path) -> (bool, String) {
    let dir = ssh_dir(state_dir);
    if !dir.exists() {
        return (
            true,
            format!(
                "{} not yet created (will be created 0700 on first open)",
                dir.display()
            ),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match fs::metadata(&dir) {
            Ok(meta) => {
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    (
                        false,
                        format!(
                            "{} has permissive mode {:o} (expected 0700)",
                            dir.display(),
                            mode
                        ),
                    )
                } else {
                    (true, format!("{} mode {:o}", dir.display(), mode))
                }
            }
            Err(e) => (false, format!("stat {} failed: {e}", dir.display())),
        }
    }
    #[cfg(not(unix))]
    {
        (true, format!("{} exists", dir.display()))
    }
}
