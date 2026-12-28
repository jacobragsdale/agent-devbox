//! What a save may contain. Pure: no I/O, no host calls.
//!
//! Two outcomes matter to a builder. A change to a frozen dependency file refuses the
//! whole save, because a tree whose manifest and lockfile disagree cannot be built. Any
//! other refused file is named and left out, and the rest is saved, so one false positive
//! never strands the work.

use std::collections::HashSet;
use std::sync::OnceLock;

use agent_devbox_protocol::{is_valid_project_path, limits, reasons, FrozenFile, RejectedFile};
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::host::CommitFile;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavePolicy {
    /// Dependency files that must stay byte-identical to the template version.
    pub frozen: Vec<FrozenFile>,
    pub max_files: usize,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
}

impl SavePolicy {
    pub fn pilot(frozen: Vec<FrozenFile>) -> Self {
        Self {
            frozen,
            max_files: limits::MAX_SAVE_FILES,
            max_file_bytes: limits::MAX_SAVE_FILE_BYTES,
            max_total_bytes: limits::MAX_SAVE_TOTAL_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveVerdict {
    /// Nothing may be saved. `reason` is a `reasons::*` value for `error.details.reason`.
    Refused {
        reason: &'static str,
        message: String,
        files: Vec<RejectedFile>,
    },
    /// `accepted` are indices into the input, in input order. `rejected` files are left
    /// out of the commit: the previous saved version of each, if any, is kept.
    Accepted {
        accepted: Vec<usize>,
        rejected: Vec<RejectedFile>,
    },
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

const DENIED_DIRS: &[&str] = agent_devbox_protocol::SAVE_IGNORED_DIRS;

const DENIED_SUFFIXES: &[&str] = &[
    ".pem", ".key", ".pfx", ".p12", ".kdbx", ".sqlite", ".sqlite3", ".db", ".parquet", ".xlsx",
    ".xls", ".zip", ".tar", ".gz", ".tgz", ".7z", ".exe", ".dll", ".so", ".pyc", ".log",
];

const BINARY_ALLOWED_SUFFIXES: &[&str] = &[".png", ".ico", ".jpg", ".jpeg", ".webp", ".woff2"];

/// Code points that HFS+ ignores when it compares names, so `.g\u{200c}it` is `.git` there.
fn is_ignorable(c: char) -> bool {
    matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')
}

/// A name that Git, or a file system it runs on, treats as `.git`: any case, an NTFS
/// stream suffix (`.git::$INDEX_ALLOCATION`), trailing dots or spaces, ignorable code
/// points, or the Windows short name (`git~1`).
fn is_dot_git(segment: &str) -> bool {
    let name: String = segment
        .chars()
        .filter(|c| !is_ignorable(*c))
        .collect::<String>()
        .to_ascii_lowercase();
    let name = name.split(':').next().unwrap_or_default();
    let name = name.trim_end_matches(['.', ' ']);
    name == ".git"
        || name
            .strip_prefix("git~")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn path_denial(path: &str) -> Option<(&'static str, String)> {
    let lower = path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    if segments.first() == Some(&".github") {
        return Some((
            reasons::FILE_WORKFLOW,
            "workflow and repository automation files are managed by the platform".into(),
        ));
    }
    // Every segment, the file name included.
    for segment in path.split('/') {
        if is_dot_git(segment) {
            return Some((
                reasons::FILE_PATH_NOT_ALLOWED,
                "`.git` belongs to Git itself and is never saved, at any depth or in any spelling"
                    .into(),
            ));
        }
        if segment.ends_with([' ', '.']) {
            return Some((
                reasons::FILE_PATH_NOT_ALLOWED,
                "a file or folder name ending in a space or a dot is never saved; Windows drops \
                 them, so the name would mean something else there"
                    .into(),
            ));
        }
        if segment.eq_ignore_ascii_case(".gitattributes") {
            return Some((
                reasons::FILE_PATH_NOT_ALLOWED,
                "`.gitattributes` is never saved: `export-ignore` and `export-subst` would make \
                 the built tree differ from the saved commit"
                    .into(),
            ));
        }
    }
    // The file name too: a preview keeps folders of these names for itself.
    if let Some(dir) = segments.iter().find(|s| DENIED_DIRS.contains(s)) {
        return Some((
            reasons::FILE_PATH_NOT_ALLOWED,
            format!("`{dir}` is a name for generated output or local state and is never saved"),
        ));
    }
    let name = segments.last().copied().unwrap_or_default();
    if name == ".env" || (name.starts_with(".env.") && name != ".env.example") {
        return Some((
            reasons::FILE_PATH_NOT_ALLOWED,
            "environment files are never saved; apps in the pilot take no credentials".into(),
        ));
    }
    if name == "id_rsa" || name == "id_ed25519" || name == ".npmrc.local" || name == ".netrc" {
        return Some((
            reasons::FILE_PATH_NOT_ALLOWED,
            "credential files are never saved".into(),
        ));
    }
    if let Some(suffix) = DENIED_SUFFIXES.iter().find(|s| name.ends_with(*s)) {
        return Some((
            reasons::FILE_PATH_NOT_ALLOWED,
            format!("`{suffix}` files (keys, datasets, archives, binaries) are never saved"),
        ));
    }
    None
}

const HARD_CODED_CREDENTIAL: &str = "hard-coded credential";
const CREDENTIAL_IN_URL: &str = "credential in a connection URL";

/// On a line, turns off the two generic rules ([`HARD_CODED_CREDENTIAL`] and
/// [`CREDENTIAL_IN_URL`]) for that line. A known token format or a private key block is
/// refused whatever the line says.
pub const ALLOW_SECRET_SCAN_MARKER: &str = "adb:allow-secret-scan";

/// Words that only describe a value, as in `your-password-here` or `changeme`.
const PLACEHOLDER_WORDS: &[&str] = &[
    "a",
    "access",
    "account",
    "actual",
    "an",
    "api",
    "apikey",
    "app",
    "auth",
    "be",
    "change",
    "changeme",
    "client",
    "database",
    "db",
    "dummy",
    "empty",
    "enter",
    "example",
    "fake",
    "goes",
    "here",
    "insert",
    "key",
    "me",
    "my",
    "none",
    "not",
    "own",
    "pass",
    "passphrase",
    "passwd",
    "password",
    "placeholder",
    "put",
    "pwd",
    "real",
    "redacted",
    "replace",
    "sample",
    "secret",
    "service",
    "set",
    "string",
    "tbd",
    "the",
    "this",
    "to",
    "todo",
    "token",
    "user",
    "username",
    "value",
    "with",
    "your",
];

/// True when the **whole** value only stands in for a credential: a reference such as
/// `<client-secret>`, `${API_KEY}`, `{{ api_key }}`, `$API_KEY` or `%API_KEY%`, a mask
/// such as `xxxxxxxx`, or placeholder words such as `your-password-here`. A placeholder
/// inside a longer value (`Xk2<pQ9…`, `your-Xk2pQ9…`) does not count. Only the two generic
/// rules consult this; a token with a known format is refused whatever it says.
fn is_placeholder_value(value: &str) -> bool {
    let name = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    };
    // An environment variable name: a real password can start with `$` or `%`.
    let env_name = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
            && s.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    };
    for (open, close) in [("${", "}"), ("{{", "}}"), ("<", ">")] {
        if let Some(inner) = value.strip_prefix(open).and_then(|v| v.strip_suffix(close)) {
            return name(inner.trim());
        }
    }
    if let Some(inner) = value.strip_prefix('%').and_then(|v| v.strip_suffix('%')) {
        return env_name(inner);
    }
    if let Some(inner) = value.strip_prefix('$') {
        return env_name(inner);
    }
    if value.chars().any(|c| matches!(c, 'x' | 'X' | '*' | '•'))
        && value
            .chars()
            .all(|c| matches!(c, 'x' | 'X' | '*' | '•' | '.' | '-' | '_'))
    {
        return true;
    }
    let mut words = value
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .peekable();
    words.peek().is_some()
        && words.all(|w| PLACEHOLDER_WORDS.contains(&w.to_ascii_lowercase().as_str()))
}

/// Whether a value is more likely a credential than a word, a route or, without quotes,
/// a name in code: it has a digit, and mixed case or several digits.
fn looks_generated(value: &str, quoted: bool) -> bool {
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    let mixed = value.bytes().any(|b| b.is_ascii_uppercase())
        && value.bytes().any(|b| b.is_ascii_lowercase());
    digits > 0 && (mixed || digits >= 4 || (quoted && !value.contains('/')))
}

struct SecretRule {
    re: Regex,
    label: &'static str,
    /// A heuristic for credentials without a known format. Its pattern captures the
    /// value; a placeholder value or the allow marker passes it. Captured as `random` or
    /// `bare` instead of `v`, the value must also look generated.
    generic: bool,
}

fn secret_patterns() -> &'static [SecretRule] {
    static PATTERNS: OnceLock<Vec<SecretRule>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let table: &[(&str, &str)] = &[
            (
                r"-----BEGIN (?:[A-Z]+ )?PRIVATE KEY(?: BLOCK)?-----",
                "private key",
            ),
            (r"\bgh[pousr]_[A-Za-z0-9]{36,}\b", "GitHub token"),
            (r"\bgithub_pat_[A-Za-z0-9_]{22,}\b", "GitHub token"),
            (r"\bAKIA[0-9A-Z]{16}\b", "AWS access key"),
            (r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b", "Slack token"),
            (r"\bAIza[0-9A-Za-z_-]{35}\b", "Google API key"),
            (r"\bsk-(?:ant-)?[A-Za-z0-9_-]{32,}\b", "API key"),
            (
                r"(?i)\bAccountKey=[A-Za-z0-9+/]{40,}={0,2}",
                "Azure storage key",
            ),
            (
                r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
                "bearer token",
            ),
            (r"\bglpat-[A-Za-z0-9_-]{20,}\b", "GitLab token"),
            (r"\bnpm_[A-Za-z0-9]{36}\b", "npm token"),
            (r"\b[rs]k_live_[0-9A-Za-z]{24,}\b", "Stripe key"),
            (
                r"(?i)\bSharedAccessKey=[A-Za-z0-9+/]{40,}={0,2}",
                "Azure shared access key",
            ),
            (
                r"(?i)\b(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqps?|mssql|sqlserver)://[^\s:/@]+:(?P<v>[^\s/@]{6,})@",
                CREDENTIAL_IN_URL,
            ),
            (
                r#"(?i)\b(?:password|passwd|pwd|secret|api[_-]?key|access[_-]?token|client[_-]?secret)\b["']?\s*[:=]\s*["'](?P<v>[^"'\s]{12,})["']"#,
                HARD_CODED_CREDENTIAL,
            ),
            // A longer name (`DB_PASSWORD`, `jwtSecret`, `SECRET_KEY`), maybe with a type.
            (
                r#"(?i)\b[a-z0-9_-]*(?:password|passwd|pwd|passphrase|secret|(?:secret|api|access|private|signing|encryption)[_-]?key|(?:access|auth|refresh|bearer)[_-]?token)["']?\]?\s*(?::\s*[a-z][a-z0-9_.]*\s*=|:=|[:=])\s*["'](?P<random>[^"'\s]{12,})["']"#,
                HARD_CODED_CREDENTIAL,
            ),
            // The same without quotes, as in an env file, YAML or a shell script.
            (
                r#"(?i)\b[a-z0-9_-]*(?:password|passwd|pwd|passphrase|secret|(?:secret|api|access|private|signing|encryption)[_-]?key|(?:access|auth|refresh|bearer)[_-]?token)["']?\s*[:=]\s*(?P<bare>[^\s"'`,;(){}\[\]<>$.]{12,})(?:[\s,;]|$)"#,
                HARD_CODED_CREDENTIAL,
            ),
        ];
        table
            .iter()
            .map(|(re, label)| SecretRule {
                re: Regex::new(re).expect("secret patterns compile"),
                label,
                generic: *label == HARD_CODED_CREDENTIAL || *label == CREDENTIAL_IN_URL,
            })
            .collect()
    })
}

/// First line that looks like a credential: `(1-based line, what it looks like)`.
pub fn find_secret(text: &str) -> Option<(u32, &'static str)> {
    for (index, line) in text.lines().enumerate() {
        let allowed = line.contains(ALLOW_SECRET_SCAN_MARKER);
        for rule in secret_patterns() {
            let found = if rule.generic {
                // Every match, so a placeholder early in the line cannot hide a real
                // value later in it.
                !allowed
                    && rule.re.captures_iter(line).any(|c| {
                        let value = |name| c.name(name).map(|v| v.as_str());
                        let suspect = value("v")
                            .or(value("random").filter(|v| looks_generated(v, true)))
                            .or(value("bare").filter(|v| looks_generated(v, false)));
                        suspect.is_some_and(|v| !is_placeholder_value(v))
                    })
            } else {
                rule.re.is_match(line)
            };
            if found {
                return Some((index as u32 + 1, rule.label));
            }
        }
    }
    None
}

fn reject(path: &str, reason: &str, detail: impl Into<String>, line: Option<u32>) -> RejectedFile {
    RejectedFile {
        path: path.to_string(),
        reason: reason.to_string(),
        detail: detail.into(),
        line,
    }
}

pub fn validate_save(files: &[CommitFile], policy: &SavePolicy) -> SaveVerdict {
    if files.len() > policy.max_files {
        return SaveVerdict::Refused {
            reason: reasons::SAVE_TOO_LARGE,
            message: format!(
                "the project has {} files; a save holds at most {}",
                files.len(),
                policy.max_files
            ),
            files: Vec::new(),
        };
    }
    let total: usize = files.iter().map(|f| f.content.len()).sum();
    if total > policy.max_total_bytes {
        return SaveVerdict::Refused {
            reason: reasons::SAVE_TOO_LARGE,
            message: format!(
                "the project is {total} bytes; a save holds at most {}",
                policy.max_total_bytes
            ),
            files: Vec::new(),
        };
    }

    let mut seen = HashSet::new();
    for file in files {
        if !seen.insert(file.path.as_str()) {
            return SaveVerdict::Refused {
                reason: "invalid_input",
                message: format!("path `{}` appears twice in the save", file.path),
                files: Vec::new(),
            };
        }
    }

    let mut frozen_changed = Vec::new();
    for frozen in &policy.frozen {
        match files.iter().find(|f| f.path == frozen.path) {
            Some(file) if sha256_hex(&file.content) == frozen.sha256 => {}
            Some(_) => frozen_changed.push(reject(
                &frozen.path,
                reasons::FILE_FROZEN,
                "dependencies are fixed by the template version; this file was changed",
                None,
            )),
            None => frozen_changed.push(reject(
                &frozen.path,
                reasons::FILE_FROZEN,
                "dependencies are fixed by the template version; this file was deleted",
                None,
            )),
        }
    }
    if !frozen_changed.is_empty() {
        return SaveVerdict::Refused {
            reason: reasons::DEPENDENCIES_FROZEN,
            message: "the save changes dependency files that the template version fixes".into(),
            files: frozen_changed,
        };
    }

    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    for (index, file) in files.iter().enumerate() {
        if !is_valid_project_path(&file.path) {
            rejected.push(reject(
                &file.path,
                reasons::FILE_PATH_NOT_ALLOWED,
                "not a plain relative project path",
                None,
            ));
            continue;
        }
        if let Some((reason, detail)) = path_denial(&file.path) {
            rejected.push(reject(&file.path, reason, detail, None));
            continue;
        }
        if file.content.len() > policy.max_file_bytes {
            rejected.push(reject(
                &file.path,
                reasons::FILE_TOO_LARGE,
                format!(
                    "{} bytes; a saved file holds at most {}",
                    file.content.len(),
                    policy.max_file_bytes
                ),
                None,
            ));
            continue;
        }
        let lower = file.path.to_ascii_lowercase();
        match std::str::from_utf8(&file.content) {
            Ok(text) if !text.contains('\0') => {
                if let Some((line, label)) = find_secret(text) {
                    rejected.push(reject(
                        &file.path,
                        reasons::FILE_SECRET,
                        format!("line {line} looks like a {label}"),
                        Some(line),
                    ));
                    continue;
                }
            }
            _ => {
                if !BINARY_ALLOWED_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
                    rejected.push(reject(
                        &file.path,
                        reasons::FILE_BINARY,
                        "binary files other than small images and fonts are never saved",
                        None,
                    ));
                    continue;
                }
            }
        }
        accepted.push(index);
    }
    SaveVerdict::Accepted { accepted, rejected }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, content: &str) -> CommitFile {
        CommitFile {
            path: path.into(),
            executable: false,
            content: content.as_bytes().to_vec(),
        }
    }

    fn policy() -> SavePolicy {
        SavePolicy::pilot(vec![FrozenFile {
            path: "frontend/pnpm-lock.yaml".into(),
            sha256: sha256_hex(b"lock v1"),
        }])
    }

    /// Credential-shaped values, built at run time so the repository's own hygiene scan
    /// never sees one.
    fn random_password() -> String {
        ["Xk2", "pQ9zLm", "4vR7tB"].concat()
    }

    fn db_url(password: &str) -> String {
        format!(
            "DB = \"{}://app:{password}@db.contoso.com/app\"",
            "postgres"
        )
    }

    #[test]
    fn known_formats_are_found_and_placeholders_are_not() {
        let npm = format!("npm_{}", "A1b2".repeat(9));
        let gitlab = format!("glpat-{}", "x7".repeat(10));
        let found = [
            format!("const t = \"{npm}\";"),
            format!("TOKEN={gitlab}"),
            db_url(&["Zq8v", "Lr2mTx"].concat()),
            format!("password = \"{}\"", random_password()),
            format!("{{ \"password\": \"{}\" }}", random_password()),
            format!("DB_PASSWORD={}", random_password()),
            format!("  - DB_PASSWORD={}  # local", random_password()),
            format!("SECRET_KEY = '{}'", random_password()),
            format!("API_KEY: str = \"{}\"", random_password()),
            format!("jwtSecret: \"{}\",", random_password()),
            format!("db_password: {}", random_password()),
            format!("SESSION_SECRET={}", "9f86d081".repeat(4)),
        ];
        for line in &found {
            assert!(find_secret(line).is_some(), "{line}");
        }
        let clean = [
            "password = \"your-password-here\"".to_string(),
            "client_secret: \"<client-secret>\"".to_string(),
            "api_key = \"${API_KEY_FROM_VAULT}\"".to_string(),
            "access_token: \"{{access_token_name}}\"".to_string(),
            "password = \"$POSTGRES_PASSWORD\"".to_string(),
            "password = \"xxxxxxxxxxxxxxxx\"".to_string(),
            "secret = \"************\"".to_string(),
            "api_key = \"example_api_key_value\"".to_string(),
            db_url("changeme"),
            db_url("${DB_PASSWORD}"),
            "url = \"https://example.com/a:b@c\"".to_string(),
            "const secret = process.env.SECRET_VALUE_NAME;".to_string(),
            "DB_PASSWORD=${DB_PASSWORD}".to_string(),
            "db_password = os.environ[\"DB_PASSWORD\"]".to_string(),
            "resetPassword: \"/api/v1/reset-password\",".to_string(),
            "RESET_PASSWORD = \"reset-password-page\"".to_string(),
            "password: passwordFromTheForm,".to_string(),
            "user_password = hash_password_v2(raw)".to_string(),
        ];
        for line in &clean {
            assert_eq!(find_secret(line), None, "{line}");
        }
    }

    #[test]
    fn a_placeholder_must_be_the_whole_value() {
        let pw = random_password();
        let found = [
            // Placeholder characters or words inside a real value.
            format!("password = \"Xk2<{}\"", &pw[3..]),
            format!("password = \"your-{pw}\""),
            format!("password = \"{pw}-example\""),
            format!("password = \"{pw}xxxx\""),
            format!("password = \"<{pw}>x\""),
            format!("api_key = \"${{{pw}\""),
            // A real password that starts with `$` is not an environment variable.
            format!("password = \"$ecret{pw}\""),
            db_url(&format!("Zq8v<{pw}")),
            db_url(&format!("example{pw}")),
            // A placeholder earlier on the line does not hide a real value after it.
            format!("password = \"your-password-here\"; secret = \"{pw}\""),
        ];
        for line in &found {
            assert_eq!(
                find_secret(line).map(|(n, _)| n),
                Some(1),
                "not found in {line}"
            );
        }
    }

    #[test]
    fn the_allow_marker_passes_only_the_generic_rules() {
        let pw = random_password();
        let marker = ALLOW_SECRET_SCAN_MARKER;
        // The two generic rules: a hard-coded password and a password in a URL.
        assert_eq!(
            find_secret(&format!("password = \"{pw}\" // {marker}")),
            None
        );
        assert_eq!(find_secret(&format!("{} # {marker}", db_url(&pw))), None);
        // A known token format or a private key block is refused whatever the line says.
        let npm = format!("npm_{}", "A1b2".repeat(9));
        let github = format!("{}_{}", "ghp", "a".repeat(36));
        let key = format!("-----BEGIN {}PRIVATE KEY-----", "RSA ");
        for line in [
            format!("const t = \"{npm}\"; // {marker}"),
            format!("token = '{github}'  # {marker}"),
            format!("{key} {marker}"),
            format!("// {marker}\n{key}"),
        ] {
            assert!(find_secret(&line).is_some(), "{line}");
        }
        // The marker covers its own line only.
        assert_eq!(
            find_secret(&format!("// {marker}\npassword = \"{pw}\"")),
            Some((2, HARD_CODED_CREDENTIAL))
        );
    }

    #[test]
    fn git_metadata_and_names_windows_rewrites_are_refused_at_any_depth() {
        let refused = [
            ".gitattributes",
            "frontend/.gitattributes",
            "a/b/.GitAttributes",
            ".git",
            "src/.git",
            ".GIT/config",
            "src/.Git/hooks/x",
            ".git./config",
            "src/.git ",
            ".git::$INDEX_ALLOCATION/x",
            "git~1/config",
            "src/GIT~2",
            "src/.g\u{200c}it",
            "notes.",
            "src./main.py",
            "docs /a.md",
        ];
        for path in refused {
            let verdict = validate_save(&[file(path, "x")], &SavePolicy::pilot(Vec::new()));
            match verdict {
                SaveVerdict::Accepted { accepted, rejected } => {
                    assert!(accepted.is_empty(), "{path:?} was accepted");
                    assert_eq!(
                        rejected[0].reason,
                        reasons::FILE_PATH_NOT_ALLOWED,
                        "{path:?}"
                    );
                }
                other => panic!("{path:?}: unexpected {other:?}"),
            }
        }
        for path in [
            ".gitignore",
            ".github-notes.md",
            "src/git.ts",
            "src/.gitkeep",
            "docs/a.b.md",
            "git~notes.md",
            ".editorconfig",
        ] {
            let verdict = validate_save(&[file(path, "x")], &SavePolicy::pilot(Vec::new()));
            assert_eq!(
                verdict,
                SaveVerdict::Accepted {
                    accepted: vec![0],
                    rejected: Vec::new()
                },
                "{path:?}"
            );
        }
        // The workflow rule still names `.github` first.
        let verdict = validate_save(
            &[file(".github/.gitattributes", "x")],
            &SavePolicy::pilot(Vec::new()),
        );
        match verdict {
            SaveVerdict::Accepted { rejected, .. } => {
                assert_eq!(rejected[0].reason, reasons::FILE_WORKFLOW)
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_changed_lockfile_refuses_the_whole_save() {
        let verdict = validate_save(
            &[
                file("frontend/pnpm-lock.yaml", "lock v2"),
                file("frontend/src/App.tsx", "export {}"),
            ],
            &policy(),
        );
        match verdict {
            SaveVerdict::Refused { reason, files, .. } => {
                assert_eq!(reason, reasons::DEPENDENCIES_FROZEN);
                assert_eq!(files[0].path, "frontend/pnpm-lock.yaml");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_suspect_file_is_named_and_the_rest_is_saved() {
        let token = format!("ghp_{}", "a".repeat(36));
        let verdict = validate_save(
            &[
                file("frontend/pnpm-lock.yaml", "lock v1"),
                file("backend/app/main.py", "print('ok')\n"),
                file(
                    "backend/app/notes.py",
                    &format!("x = 1\ntoken = '{token}'\n"),
                ),
                file(".github/workflows/x.yml", "on: push"),
                file("backend/.env", "A=1"),
                file("node_modules/a/index.js", "x"),
                file("backend/dist", "x"),
            ],
            &policy(),
        );
        match verdict {
            SaveVerdict::Accepted { accepted, rejected } => {
                assert_eq!(accepted, vec![0, 1]);
                let by_path: Vec<_> = rejected
                    .iter()
                    .map(|r| (r.path.as_str(), r.reason.as_str(), r.line))
                    .collect();
                assert_eq!(
                    by_path,
                    vec![
                        ("backend/app/notes.py", reasons::FILE_SECRET, Some(2)),
                        (".github/workflows/x.yml", reasons::FILE_WORKFLOW, None),
                        ("backend/.env", reasons::FILE_PATH_NOT_ALLOWED, None),
                        (
                            "node_modules/a/index.js",
                            reasons::FILE_PATH_NOT_ALLOWED,
                            None
                        ),
                        ("backend/dist", reasons::FILE_PATH_NOT_ALLOWED, None),
                    ]
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
