//! `devbox.toml` in the project root: the preview, screenshot and check commands.
//!
//! ```toml
//! [preview]
//! command = "pnpm --dir frontend dev --host 127.0.0.1 --port 5173 --strictPort"
//! port = 5173          # default 5173
//! health_path = "/"    # default "/"
//!
//! [screenshot]
//! command = "..."      # optional; replaces the default headless Chromium
//!
//! [[check]]
//! name = "typecheck"
//! command = "pnpm --dir frontend exec tsc --noEmit"
//! timeout_secs = 300   # optional, default 120, at most 900
//! ```
//!
//! Unknown keys are ignored so templates can add settings before the helper reads them.

use std::fs;
use std::io;
use std::path::Path;

use agent_devbox_protocol::{ToolError, PREVIEW_PORT, PROJECT_CONFIG_PATH};
use serde::Deserialize;

use crate::files::resolve;
use crate::process::MAX_RUN_TIMEOUT_SECS;
use crate::util::{internal, reason, tool_err, with_hint};

const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_CHECKS: usize = 20;
const MAX_CHECK_NAME: usize = 64;
/// The frozen-file comparison that every check run starts with.
pub const DEPENDENCIES_CHECK: &str = "dependencies";

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ProjectConfig {
    #[serde(default)]
    pub preview: Option<PreviewConfig>,
    #[serde(default)]
    pub screenshot: Option<ScreenshotConfig>,
    #[serde(default, rename = "check")]
    pub checks: Vec<CheckConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PreviewConfig {
    pub command: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_health_path")]
    pub health_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ScreenshotConfig {
    #[serde(default)]
    pub command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CheckConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub timeout_secs: Option<u32>,
}

fn default_port() -> u16 {
    PREVIEW_PORT
}

fn default_health_path() -> String {
    "/".to_string()
}

impl ProjectConfig {
    /// Syntax and types only. Each section is checked where it is used, so a mistake in
    /// one `[[check]]` does not stop the preview.
    pub fn parse(raw: &str) -> Result<Self, String> {
        toml::from_str(raw).map_err(|e| e.to_string().trim().to_string())
    }

    pub fn preview(&self) -> Result<Option<&PreviewConfig>, String> {
        let Some(preview) = &self.preview else {
            return Ok(None);
        };
        if preview.command.trim().is_empty() {
            return Err("[preview] command is empty".into());
        }
        if preview.port == 0 {
            return Err("[preview] port must be between 1 and 65535".into());
        }
        if !preview.health_path.starts_with('/')
            || preview
                .health_path
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("[preview] health_path must start with `/` and contain no spaces".into());
        }
        Ok(Some(preview))
    }

    pub fn screenshot_command(&self) -> Result<Option<&str>, String> {
        match self.screenshot.as_ref().and_then(|s| s.command.as_deref()) {
            Some(command) if command.trim().is_empty() => {
                Err("[screenshot] command is empty".into())
            }
            other => Ok(other),
        }
    }

    pub fn checks(&self) -> Result<&[CheckConfig], String> {
        if self.checks.len() > MAX_CHECKS {
            return Err(format!(
                "at most {MAX_CHECKS} [[check]] entries are allowed"
            ));
        }
        let mut names = std::collections::HashSet::new();
        for (index, check) in self.checks.iter().enumerate() {
            let name = check.name.trim();
            if name.is_empty() || name.len() > MAX_CHECK_NAME || name.chars().any(char::is_control)
            {
                return Err(format!(
                    "[[check]] {index}: name must be 1 to {MAX_CHECK_NAME} characters"
                ));
            }
            if name == DEPENDENCIES_CHECK {
                return Err(format!(
                    "[[check]] {index}: `{DEPENDENCIES_CHECK}` is reserved for the built-in frozen-file check; rename this check"
                ));
            }
            if !names.insert(name) {
                return Err(format!("[[check]] {index}: name `{name}` is used twice"));
            }
            if check.command.trim().is_empty() {
                return Err(format!("[[check]] `{name}`: command is empty"));
            }
            if let Some(secs) = check.timeout_secs {
                if secs == 0 || secs > MAX_RUN_TIMEOUT_SECS {
                    return Err(format!(
                        "[[check]] `{name}`: timeout_secs must be between 1 and {MAX_RUN_TIMEOUT_SECS}"
                    ));
                }
            }
        }
        Ok(&self.checks)
    }

    /// The configured preview port, or the default when the section is absent or invalid.
    pub fn preview_port(&self) -> u16 {
        self.preview()
            .ok()
            .flatten()
            .map_or(PREVIEW_PORT, |p| p.port)
    }
}

/// The error for a `devbox.toml` problem.
pub fn invalid(problem: String) -> ToolError {
    with_hint(
        tool_err(reason::INVALID_INPUT, format!("devbox.toml: {problem}")),
        "Fix devbox.toml in the project root.",
    )
}

/// Reads `devbox.toml` from the project root. A missing file is the empty configuration.
pub fn load(root: &Path) -> Result<ProjectConfig, ToolError> {
    let resolved = resolve(root, PROJECT_CONFIG_PATH)?;
    let meta = match fs::metadata(&resolved.abs) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ProjectConfig::default()),
        Err(e) => return Err(internal("cannot read devbox.toml", e)),
    };
    if !meta.is_file() {
        return Err(invalid("is not a regular file".into()));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(invalid(format!("is larger than {MAX_CONFIG_BYTES} bytes")));
    }
    let raw = fs::read(&resolved.abs).map_err(|e| internal("cannot read devbox.toml", e))?;
    let raw = String::from_utf8(raw).map_err(|_| invalid("is not UTF-8 text".into()))?;
    ProjectConfig::parse(&raw).map_err(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_schema_and_ignores_unknown_keys() {
        let cfg = ProjectConfig::parse(
            r#"
            future_key = true
            [preview]
            command = "pnpm dev"
            extra = 1
            [[check]]
            name = "types"
            command = "tsc --noEmit"
            timeout_secs = 300
            [[check]]
            name = "tests"
            command = "pytest -q"
            "#,
        )
        .unwrap();
        let preview = cfg.preview.as_ref().unwrap();
        assert_eq!(preview.port, PREVIEW_PORT);
        assert_eq!(preview.health_path, "/");
        assert_eq!(cfg.checks.len(), 2);
        assert_eq!(cfg.checks[0].timeout_secs, Some(300));
        assert_eq!(ProjectConfig::parse("").unwrap(), ProjectConfig::default());
    }

    #[test]
    fn malformed_files_name_the_problem() {
        for (raw, needle) in [
            ("[preview]\nport = 3000\n", "command"),
            ("[preview]\ncommand = \"x\"\nport = 70000\n", "port"),
            ("[preview]\ncommand = \"x\"\nhealth_path = \"health\"\n", "health_path"),
            ("[[check]]\nname = \"a\"\ncommand = \"\"\n", "command is empty"),
            ("[[check]]\nname = \"dependencies\"\ncommand = \"x\"\n", "reserved"),
            (
                "[[check]]\nname = \"a\"\ncommand = \"x\"\n[[check]]\nname = \"a\"\ncommand = \"y\"\n",
                "twice",
            ),
            ("[[check]]\nname = \"a\"\ncommand = \"x\"\ntimeout_secs = 901\n", "timeout_secs"),
            ("[preview\n", "TOML"),
        ] {
            let err = ProjectConfig::parse(raw)
                .and_then(|cfg| {
                    cfg.preview()?;
                    cfg.screenshot_command()?;
                    cfg.checks().map(|_| ())
                })
                .unwrap_err();
            assert!(
                err.to_lowercase().contains(&needle.to_lowercase()),
                "{raw:?}: {err}"
            );
        }
    }

    #[test]
    fn a_bad_check_does_not_hide_the_preview() {
        let cfg = ProjectConfig::parse(
            "[preview]\ncommand = \"scripts/dev.sh\"\n[[check]]\nname = \"dependencies\"\ncommand = \"x\"\n",
        )
        .unwrap();
        assert_eq!(cfg.preview().unwrap().unwrap().command, "scripts/dev.sh");
        assert!(cfg.checks().unwrap_err().contains("reserved"));
    }

    #[test]
    fn load_reports_invalid_input_and_tolerates_absence() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load(tmp.path()).unwrap(), ProjectConfig::default());
        fs::write(tmp.path().join("devbox.toml"), "[preview]\nport = \"x\"\n").unwrap();
        let err = load(tmp.path()).unwrap_err();
        assert_eq!(err.reason, "invalid_input");
        assert!(err.message.starts_with("devbox.toml:"));
    }
}
