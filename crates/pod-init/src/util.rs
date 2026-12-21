//! Small helpers shared by the project, tool and process modules.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use agent_devbox_protocol::ToolError;
use sha2::{Digest, Sha256};

/// `ToolError.reason` values that are not in `agent_devbox_protocol::reasons`.
pub mod reason {
    pub const INVALID_INPUT: &str = "invalid_input";
    pub const NOT_FOUND: &str = "not_found";
    pub const INTERNAL: &str = "internal";
    pub const TIMEOUT: &str = "timeout";
    pub const CANCELLED: &str = "cancelled";
    pub const SETUP_REQUIRED: &str = "setup_required";
    /// A project command (preview, screenshot browser) failed on its own terms.
    pub const RUNTIME_ERROR: &str = "runtime_error";
}

/// Temporary files written next to their target before the rename. Never part of a tree.
pub(crate) const TEMP_PREFIX: &str = ".adb-tmp-";

pub(crate) fn tool_err(reason: &str, message: impl Into<String>) -> ToolError {
    ToolError {
        reason: reason.to_string(),
        message: message.into(),
        hint: None,
    }
}

pub(crate) fn with_hint(mut err: ToolError, hint: impl Into<String>) -> ToolError {
    err.hint = Some(hint.into());
    err
}

pub(crate) fn internal(context: &str, err: impl std::fmt::Display) -> ToolError {
    tool_err(reason::INTERNAL, format!("{context}: {err}"))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `sha256:<hex>` of a whole file: the revision a caller passes back on write.
pub fn revision_of(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

/// Lowercase hex without an optional `sha256:` prefix, for comparing published hashes.
pub(crate) fn normalize_sha(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("sha256:")
        .to_ascii_lowercase()
}

/// The last `max` bytes of `bytes`, starting on a UTF-8 character boundary. The flag is
/// true when anything was cut.
pub(crate) fn utf8_tail(bytes: &[u8], max: usize) -> (String, bool) {
    if bytes.len() <= max {
        return (String::from_utf8_lossy(bytes).into_owned(), false);
    }
    let mut start = bytes.len() - max;
    while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    (String::from_utf8_lossy(&bytes[start..]).into_owned(), true)
}

/// The longest prefix of `text` that is at most `max` bytes and ends on a character boundary.
pub(crate) fn utf8_head(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Writes `bytes` to a temporary file in the target's directory and renames it over the
/// target, so a reader sees the old or the new content and never a partial file.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: u32, durable: bool) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let tmp = dir.join(format!("{TEMP_PREFIX}{}", uuid::Uuid::new_v4().as_simple()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        file.write_all(bytes)?;
        if durable {
            file.sync_all()?;
        }
        drop(file);
        // The umask applies at creation; set the exact mode before the file becomes visible.
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Last `max` bytes of a file, cut on a character boundary. Empty when unreadable.
pub(crate) fn file_tail(path: &Path, max: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max as u64);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(max);
    if file.take(max as u64).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    utf8_tail(&buf, max).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tails_and_heads_cut_on_character_boundaries() {
        let text = "aé€😀";
        let (tail, cut) = utf8_tail(text.as_bytes(), 5);
        assert!(cut);
        assert_eq!(tail, "😀");
        let (tail, cut) = utf8_tail(text.as_bytes(), 100);
        assert!(!cut);
        assert_eq!(tail, text);
        assert_eq!(utf8_head(text, 2), "a");
        assert_eq!(utf8_head(text, 3), "aé");
        assert_eq!(normalize_sha("sha256:ABCD"), "abcd");
    }

    #[test]
    fn atomic_write_sets_mode_and_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("run.sh");
        write_atomic(&target, b"#!/bin/sh\n", 0o755, true).unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}
