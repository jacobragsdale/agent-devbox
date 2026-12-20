use std::io::Write;
use std::path::{Path, PathBuf};

use agent_devbox_protocol::{redact_json, redact_text, Envelope, ErrorCode, MAX_STDOUT_BYTES};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::spill_dir;
use crate::error::{CliError, CliResult};
use crate::ssh::write_private_file_atomic;

/// Serializes an `Envelope<T>` to JSON with secret redaction and the 12 KB stdout bound.
/// If the serialized JSON exceeds `MAX_STDOUT_BYTES`, the full redacted JSON is written
/// to `<state_dir>/spill/<ts>.json` (0600 on Unix / owner-only ACL on Windows) and a
/// compact bounded envelope referencing the spill path is returned.
pub fn format_bounded_json<T: Serialize>(
    envelope: &Envelope<T>,
    state_dir: &Path,
    extra_secrets: &[&str],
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
    let redacted = redact_text(&raw, extra_secrets);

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

pub fn emit_json<T: Serialize>(
    envelope: &Envelope<T>,
    state_dir: &Path,
    extra_secrets: &[&str],
) -> CliResult<()> {
    let formatted = format_bounded_json(envelope, state_dir, extra_secrets)?;
    write_stdout_line(&formatted)
}
