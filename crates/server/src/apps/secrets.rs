//! Shared secrets for the deployers and the gateway. A file-backed secret is read again
//! whenever the file changes, so rotating it needs no restart. A secret that cannot be
//! read matches nothing.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::auth::constant_time_eq;

/// Below this many bytes a secret is refused as too weak to guard anything.
pub const MIN_SECRET_BYTES: usize = 16;

#[derive(Clone)]
pub enum SecretSource {
    /// Fixed for the life of the process (tests and `--dev-auth`).
    Value(Arc<str>),
    File(Arc<FileSecret>),
}

pub struct FileSecret {
    path: PathBuf,
    /// `(modified, length, trimmed contents)` of the last read.
    cached: Mutex<Option<(Option<SystemTime>, u64, String)>>,
}

impl fmt::Debug for SecretSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(_) => f.write_str("SecretSource::Value(<redacted>)"),
            Self::File(file) => write!(f, "SecretSource::File({})", file.path.display()),
        }
    }
}

impl SecretSource {
    pub fn value(secret: impl Into<String>) -> Self {
        Self::Value(Arc::from(secret.into()))
    }

    pub fn file(path: impl AsRef<Path>) -> Self {
        Self::File(Arc::new(FileSecret {
            path: path.as_ref().to_path_buf(),
            cached: Mutex::new(None),
        }))
    }

    /// The current secret, or `None` when it is missing, unreadable or too short.
    pub fn current(&self) -> Option<String> {
        let secret = match self {
            Self::Value(v) => v.trim().to_string(),
            Self::File(file) => file.read()?,
        };
        (secret.len() >= MIN_SECRET_BYTES).then_some(secret)
    }

    /// Constant-time comparison with the current secret.
    pub fn matches(&self, presented: &str) -> bool {
        match self.current() {
            Some(secret) => constant_time_eq(secret.as_bytes(), presented.trim().as_bytes()),
            None => false,
        }
    }
}

impl FileSecret {
    fn read(&self) -> Option<String> {
        let meta = match std::fs::metadata(&self.path) {
            Ok(meta) => meta,
            Err(err) => {
                tracing::warn!(path = %self.path.display(), error = %err, "secret file unreadable");
                return None;
            }
        };
        let stamp = (meta.modified().ok(), meta.len());
        let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((modified, len, value)) = cached.as_ref() {
            if (*modified, *len) == stamp {
                return Some(value.clone());
            }
        }
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => {
                let value = raw.trim().to_string();
                *cached = Some((stamp.0, stamp.1, value.clone()));
                Some(value)
            }
            Err(err) => {
                tracing::warn!(path = %self.path.display(), error = %err, "secret file unreadable");
                *cached = None;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_secrets_follow_the_file_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let secret = SecretSource::file(&path);
        assert!(!secret.matches("anything-at-all-123"));
        std::fs::write(&path, "first-secret-value-0001\n").unwrap();
        assert!(secret.matches("first-secret-value-0001"));
        std::fs::write(&path, "second-secret-value-000002\n").unwrap();
        assert!(!secret.matches("first-secret-value-0001"));
        assert!(secret.matches("second-secret-value-000002"));
        std::fs::write(&path, "short\n").unwrap();
        assert!(!secret.matches("short"));
        assert!(format!("{secret:?}").contains("token"));
        let fixed = SecretSource::value("fixed-secret-value-0003");
        assert!(fixed.matches("fixed-secret-value-0003"));
        assert!(!fixed.matches("fixed-secret-value-0004"));
        assert!(!format!("{fixed:?}").contains("fixed-secret"));
    }
}
