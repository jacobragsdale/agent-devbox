use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use agent_devbox_protocol::{redact_json, redact_text, Envelope, ErrorCode, MAX_STDOUT_BYTES};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use tempfile::NamedTempFile;

use crate::config::spill_dir;
use crate::error::{CliError, CliResult};

/// Serializes an `Envelope<T>` to JSON with secret redaction and the 12 KB stdout bound.
/// If the serialized JSON exceeds `MAX_STDOUT_BYTES`, the full redacted JSON is written
/// to `<state_dir>/spill/<ts>.json` (0600 on Unix / owner-only ACL on Windows) and a
/// compact bounded envelope referencing the spill path is returned.
pub fn format_bounded_json<T: Serialize>(
    envelope: &Envelope<T>,
    state_dir: &Path,
) -> CliResult<String> {
    let mut value = serde_json::to_value(envelope).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to serialize output JSON: {e}"),
        )
    })?;
    redact_json(&mut value);

    let raw = serde_json::to_string_pretty(&value).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to format output JSON: {e}"),
        )
    })?;
    let redacted = redact_text(&raw, &[]);

    if redacted.len() <= MAX_STDOUT_BYTES {
        return Ok(redacted);
    }

    // Spill full redacted JSON to <state_dir>/spill/<ts>.json.
    let spill_path = write_spill_file(state_dir, redacted.as_bytes())?;
    let total_bytes = redacted.len();

    let compact = match &value {
        Value::Object(map) if map.get("ok") == Some(&Value::Bool(true)) => {
            json!({
                "ok": true,
                "data": {
                    "truncated": true,
                    "total_bytes": total_bytes,
                    "max_stdout_bytes": MAX_STDOUT_BYTES,
                    "spill_path": spill_path.to_string_lossy(),
                    "summary": summarize_value(map.get("data"))
                }
            })
        }
        Value::Object(map) if map.get("ok") == Some(&Value::Bool(false)) => {
            json!({
                "ok": false,
                "error": {
                    "code": map.get("error").and_then(|e| e.get("code")).cloned().unwrap_or(json!("internal")),
                    "message": "error response exceeded stdout cap; see spill_path",
                    "spill_path": spill_path.to_string_lossy(),
                    "total_bytes": total_bytes
                }
            })
        }
        _ => {
            json!({
                "ok": true,
                "data": {
                    "truncated": true,
                    "total_bytes": total_bytes,
                    "spill_path": spill_path.to_string_lossy()
                }
            })
        }
    };

    serde_json::to_string_pretty(&compact).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to serialize compact spill envelope: {e}"),
        )
    })
}

fn summarize_value(data: Option<&Value>) -> Value {
    match data {
        Some(Value::Object(map)) => {
            let mut summary = serde_json::Map::new();
            for (k, v) in map {
                match v {
                    Value::Array(items) => {
                        summary.insert(k.clone(), json!({ "count": items.len() }));
                    }
                    Value::String(s) if s.len() > 120 => {
                        summary.insert(k.clone(), json!({ "len": s.len() }));
                    }
                    Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => {
                        summary.insert(k.clone(), v.clone());
                    }
                    Value::Object(inner) => {
                        summary.insert(k.clone(), json!({ "keys": inner.len() }));
                    }
                }
            }
            Value::Object(summary)
        }
        Some(Value::Array(items)) => json!({ "count": items.len() }),
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

fn write_spill_file(state_dir: &Path, bytes: &[u8]) -> CliResult<PathBuf> {
    let dir = spill_dir(state_dir);
    let ts = Utc::now().format("%Y%m%dT%H%M%S%.6fZ");
    let path = dir.join(format!("{ts}.json"));
    write_private_file_atomic(&path, bytes)?;
    Ok(path)
}

/// Ensures a directory exists with owner-only permissions (`0700` on Unix, ACL via `icacls` on Windows).
fn ensure_private_dir(dir: &Path) -> CliResult<()> {
    fs::create_dir_all(dir).map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to create directory `{}`: {e}", dir.display()),
        )
    })?;
    set_owner_only_permissions(dir, true)
}

/// Atomically writes `bytes` to `dest` with owner-only permissions (`0600` on Unix, ACL via `icacls` on Windows).
fn write_private_file_atomic(dest: &Path, bytes: &[u8]) -> CliResult<()> {
    let parent = dest.parent().ok_or_else(|| {
        CliError::new(
            ErrorCode::Internal,
            format!(
                "destination path `{}` has no parent directory",
                dest.display()
            ),
        )
    })?;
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

pub fn write_stdout_line(line: &str) -> CliResult<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}").map_err(|e| {
        CliError::new(
            ErrorCode::Internal,
            format!("failed to write to stdout: {e}"),
        )
    })?;
    out.flush()
        .map_err(|e| CliError::new(ErrorCode::Internal, format!("failed to flush stdout: {e}")))?;
    Ok(())
}

pub fn write_stderr_line(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

pub fn emit_json<T: Serialize>(envelope: &Envelope<T>, state_dir: &Path) -> CliResult<()> {
    let formatted = format_bounded_json(envelope, state_dir)?;
    write_stdout_line(&formatted)
}
