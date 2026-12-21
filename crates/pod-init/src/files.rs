//! File tools: read, write, edit, delete, list and search inside the project root.
//!
//! Every path is resolved against the project root and must stay inside it after the
//! existing part of the path is resolved through symlinks.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use agent_devbox_protocol::{
    is_valid_project_path, limits, reasons, ListEntry, SearchMatch, TextEdit, ToolError,
    ToolResult, SAVE_IGNORED_DIRS,
};
use regex::{Regex, RegexBuilder};
use walkdir::WalkDir;

use crate::util::{
    internal, reason, revision_of, tool_err, utf8_head, with_hint, write_atomic, TEMP_PREFIX,
};

/// Larger files are refused by read, write and edit: they are not source an agent edits.
pub const MAX_TEXT_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_READ_LINES: u32 = 400;
const SEARCH_MAX_FILE_BYTES: u64 = 1024 * 1024;
const SEARCH_LINE_BYTES: usize = 300;
const DEFAULT_SEARCH_RESULTS: u32 = 50;
const MAX_SEARCH_RESULTS: u32 = 200;
const DEFAULT_LIST_DEPTH: u32 = 2;
const MAX_LIST_DEPTH: u32 = 6;
const MAX_LIST_ENTRIES: usize = 500;
const NEW_FILE_MODE: u32 = 0o644;

pub(crate) fn is_ignored_dir(name: &str) -> bool {
    SAVE_IGNORED_DIRS.contains(&name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub abs: PathBuf,
    /// Forward-slash path relative to the project root; empty for the root itself.
    pub rel: String,
}

fn outside(input: &str) -> ToolError {
    with_hint(
        tool_err(
            reasons::PATH_OUTSIDE_PROJECT,
            format!("`{input}` is outside the project"),
        ),
        "Use a path relative to the project root.",
    )
}

/// Resolves `input` (relative, or absolute under `root`) to a path inside `root`.
pub fn resolve(root: &Path, input: &str) -> Result<Resolved, ToolError> {
    if input.contains('\0') {
        return Err(tool_err(reason::INVALID_INPUT, "path contains a NUL byte"));
    }
    let raw = Path::new(input);
    let relative = if raw.is_absolute() {
        raw.strip_prefix(root).map_err(|_| outside(input))?
    } else {
        raw
    };
    let mut parts: Vec<&str> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                parts.push(
                    part.to_str().ok_or_else(|| {
                        tool_err(reason::INVALID_INPUT, "path is not valid UTF-8")
                    })?,
                );
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(outside(input));
            }
        }
    }
    let rel = parts.join("/");
    let abs = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(&rel)
    };

    let canonical_root = root
        .canonicalize()
        .map_err(|e| internal("the project root is not readable", e))?;
    let mut probe = abs.clone();
    loop {
        match probe.canonicalize() {
            Ok(real) => {
                if !real.starts_with(&canonical_root) {
                    return Err(outside(input));
                }
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !probe.pop() {
                    return Err(outside(input));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotADirectory => {
                return Err(tool_err(
                    reason::INVALID_INPUT,
                    format!("a parent of `{rel}` is a file"),
                ));
            }
            Err(e) => return Err(internal(&format!("cannot resolve `{rel}`"), e)),
        }
    }
    Ok(Resolved { abs, rel })
}

/// Resolution for a path the caller will create, replace or delete.
pub(crate) fn resolve_file_for_change(root: &Path, input: &str) -> Result<Resolved, ToolError> {
    let resolved = resolve(root, input)?;
    if !is_valid_project_path(&resolved.rel) {
        return Err(tool_err(
            reason::INVALID_INPUT,
            format!("`{input}` is not a valid project file path"),
        ));
    }
    Ok(resolved)
}

/// Resolution for a file whose content the caller writes. A folder that is never saved is
/// refused: source put there would be gone with the disk.
fn resolve_file_for_write(root: &Path, input: &str) -> Result<Resolved, ToolError> {
    let resolved = resolve_file_for_change(root, input)?;
    let folders = resolved.rel.split('/').rev().skip(1);
    if let Some(folder) = folders.into_iter().find(|name| is_ignored_dir(name)) {
        return Err(with_hint(
            tool_err(
                reasons::FILE_PATH_NOT_ALLOWED,
                format!(
                    "`{}` is in a `{folder}` folder, which is for generated files and is never saved. Nothing was written.",
                    resolved.rel
                ),
            ),
            format!(
                "Put source in a folder with another name. Never saved: {}.",
                SAVE_IGNORED_DIRS.join(", ")
            ),
        ));
    }
    Ok(resolved)
}

/// Bytes and mode of an existing regular file, `None` when it does not exist.
fn read_current(resolved: &Resolved) -> Result<Option<(Vec<u8>, u32)>, ToolError> {
    let meta = match fs::metadata(&resolved.abs) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(internal(&format!("cannot read `{}`", resolved.rel), e)),
    };
    if meta.is_dir() {
        return Err(tool_err(
            reason::INVALID_INPUT,
            format!("`{}` is a directory", resolved.rel),
        ));
    }
    if meta.len() > MAX_TEXT_FILE_BYTES {
        return Err(too_large(&resolved.rel, meta.len()));
    }
    let bytes = fs::read(&resolved.abs)
        .map_err(|e| internal(&format!("cannot read `{}`", resolved.rel), e))?;
    Ok(Some((bytes, meta.permissions().mode() & 0o7777)))
}

fn too_large(rel: &str, len: u64) -> ToolError {
    tool_err(
        reason::INVALID_INPUT,
        format!(
            "`{rel}` is {len} bytes; the file tools handle text files up to {MAX_TEXT_FILE_BYTES} bytes"
        ),
    )
}

fn as_text<'a>(rel: &str, bytes: &'a [u8]) -> Result<&'a str, ToolError> {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(text),
        _ => Err(tool_err(
            reason::INVALID_INPUT,
            format!("`{rel}` is a binary file, not UTF-8 text; the file tools handle text only"),
        )),
    }
}

fn check_revision(rel: &str, current: &[u8], expected: &str) -> Result<(), ToolError> {
    let actual = revision_of(current);
    if actual != expected {
        return Err(with_hint(
            tool_err(
                reasons::REVISION_MISMATCH,
                format!("`{rel}` changed since revision {expected}; it is now {actual}. Nothing was written."),
            ),
            "Read the file again and retry with its current revision.",
        ));
    }
    Ok(())
}

fn write_file(resolved: &Resolved, bytes: &[u8], mode: u32) -> Result<(), ToolError> {
    if let Some(parent) = resolved.abs.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            internal(
                &format!("cannot create the folder for `{}`", resolved.rel),
                e,
            )
        })?;
    }
    write_atomic(&resolved.abs, bytes, mode, false)
        .map_err(|e| internal(&format!("cannot write `{}`", resolved.rel), e))
}

pub fn read(
    root: &Path,
    path: &str,
    offset: Option<u32>,
    limit: Option<u32>,
) -> Result<ToolResult, ToolError> {
    let resolved = resolve(root, path)?;
    if resolved.rel.is_empty() {
        return Err(tool_err(
            reason::INVALID_INPUT,
            "give a file path; use list for folders",
        ));
    }
    let Some((bytes, _)) = read_current(&resolved)? else {
        return Err(tool_err(
            reason::NOT_FOUND,
            format!("no file `{}`", resolved.rel),
        ));
    };
    let text = as_text(&resolved.rel, &bytes)?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total = lines.len();
    let first = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(DEFAULT_READ_LINES).max(1) as usize;
    let start = (first as usize - 1).min(total);
    let mut content = String::new();
    let mut next = start;
    let mut truncated = false;
    while next < total && next - start < limit {
        let line = lines[next];
        if content.len() + line.len() > limits::MAX_TOOL_TEXT_BYTES {
            if content.is_empty() {
                content.push_str(utf8_head(line, limits::MAX_TOOL_TEXT_BYTES));
            }
            truncated = true;
            break;
        }
        content.push_str(line);
        next += 1;
    }
    if next < total {
        truncated = true;
    }
    Ok(ToolResult::File {
        path: resolved.rel,
        content,
        revision: revision_of(&bytes),
        total_lines: total as u32,
        first_line: first,
        truncated,
    })
}

pub fn write(
    root: &Path,
    path: &str,
    content: &str,
    expected_revision: Option<&str>,
) -> Result<ToolResult, ToolError> {
    let resolved = resolve_file_for_write(root, path)?;
    if content.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err(too_large(&resolved.rel, content.len() as u64));
    }
    let current = read_current(&resolved)?;
    let mismatch = |message: String, hint: &str| {
        Err(with_hint(
            tool_err(reasons::REVISION_MISMATCH, message),
            hint,
        ))
    };
    let mode = match (expected_revision, &current) {
        (None, Some(_)) => {
            return mismatch(
                format!("`{}` already exists. Nothing was written.", resolved.rel),
                "Read it and pass its revision to replace it, or edit it.",
            );
        }
        (Some(expected), None) => {
            return mismatch(
                format!(
                    "`{}` no longer exists (expected revision {expected}). Nothing was written.",
                    resolved.rel
                ),
                "Write it without expected_revision to create it again.",
            );
        }
        (Some(expected), Some((bytes, mode))) => {
            check_revision(&resolved.rel, bytes, expected)?;
            *mode
        }
        (None, None) => NEW_FILE_MODE,
    };
    write_file(&resolved, content.as_bytes(), mode)?;
    Ok(ToolResult::Written {
        path: resolved.rel,
        revision: revision_of(content.as_bytes()),
        replacements: 0,
    })
}

/// The file uses CRLF and the edit was written with bare LF: match it as CRLF instead.
fn crlf_variant(text: &str, old: &str) -> bool {
    text.contains("\r\n") && old.contains('\n') && !old.contains('\r')
}

fn to_crlf(s: &str) -> String {
    if s.contains('\r') {
        s.to_string()
    } else {
        s.replace('\n', "\r\n")
    }
}

pub fn edit(
    root: &Path,
    path: &str,
    expected_revision: &str,
    edits: &[TextEdit],
) -> Result<ToolResult, ToolError> {
    let resolved = resolve_file_for_write(root, path)?;
    if edits.is_empty() {
        return Err(tool_err(reason::INVALID_INPUT, "no edits given"));
    }
    let Some((bytes, mode)) = read_current(&resolved)? else {
        return Err(tool_err(
            reason::NOT_FOUND,
            format!("no file `{}`", resolved.rel),
        ));
    };
    check_revision(&resolved.rel, &bytes, expected_revision)?;
    let mut text = as_text(&resolved.rel, &bytes)?.to_string();
    let mut replacements = 0u32;
    for (index, edit) in edits.iter().enumerate() {
        if edit.old.is_empty() {
            return Err(tool_err(
                reason::INVALID_INPUT,
                format!("edit {index}: `old` is empty. Nothing was written."),
            ));
        }
        let mut old = edit.old.clone();
        let mut new = edit.new.clone();
        let mut count = text.matches(old.as_str()).count();
        if count == 0 && crlf_variant(&text, &old) {
            let crlf_old = to_crlf(&old);
            let crlf_count = text.matches(crlf_old.as_str()).count();
            if crlf_count > 0 {
                old = crlf_old;
                new = to_crlf(&new);
                count = crlf_count;
            }
        }
        if count == 0 || (count > 1 && !edit.replace_all) {
            let why = if count == 0 {
                "was not found (0 matches)".to_string()
            } else {
                format!("matches {count} times; add surrounding text to make it unique or set replace_all")
            };
            return Err(tool_err(
                reason::INVALID_INPUT,
                format!(
                    "edit {index}: `old` {why} in `{}`. Nothing was written.",
                    resolved.rel
                ),
            ));
        }
        text = if edit.replace_all {
            text.replace(old.as_str(), &new)
        } else {
            text.replacen(old.as_str(), &new, 1)
        };
        replacements += count as u32;
    }
    if text.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err(too_large(&resolved.rel, text.len() as u64));
    }
    write_file(&resolved, text.as_bytes(), mode)?;
    Ok(ToolResult::Written {
        path: resolved.rel,
        revision: revision_of(text.as_bytes()),
        replacements,
    })
}

pub fn delete(root: &Path, path: &str, expected_revision: &str) -> Result<ToolResult, ToolError> {
    let resolved = resolve_file_for_change(root, path)?;
    let Some((bytes, _)) = read_current(&resolved)? else {
        return Err(tool_err(
            reason::NOT_FOUND,
            format!("no file `{}`", resolved.rel),
        ));
    };
    check_revision(&resolved.rel, &bytes, expected_revision)?;
    fs::remove_file(&resolved.abs)
        .map_err(|e| internal(&format!("cannot delete `{}`", resolved.rel), e))?;
    Ok(ToolResult::Deleted { path: resolved.rel })
}

fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

pub fn list(root: &Path, path: &str, depth: Option<u32>) -> Result<ToolResult, ToolError> {
    let resolved = resolve(root, path)?;
    let meta = fs::metadata(&resolved.abs).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            tool_err(reason::NOT_FOUND, format!("no folder `{}`", resolved.rel))
        } else {
            internal(&format!("cannot list `{}`", resolved.rel), e)
        }
    })?;
    if !meta.is_dir() {
        return Err(tool_err(
            reason::INVALID_INPUT,
            format!("`{}` is a file; use read", resolved.rel),
        ));
    }
    let depth = depth.unwrap_or(DEFAULT_LIST_DEPTH).clamp(1, MAX_LIST_DEPTH);
    let mut entries = Vec::new();
    let mut truncated = false;
    list_dir(
        &resolved.abs,
        &resolved.rel,
        1,
        depth,
        &mut entries,
        &mut truncated,
    )
    .map_err(|e| internal(&format!("cannot list `{}`", resolved.rel), e))?;
    Ok(ToolResult::Listing { entries, truncated })
}

fn list_dir(
    dir: &Path,
    prefix: &str,
    level: u32,
    depth: u32,
    entries: &mut Vec<ListEntry>,
    truncated: &mut bool,
) -> io::Result<()> {
    let mut items: Vec<fs::DirEntry> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    items.sort_by_key(|item| item.file_name());
    for item in items {
        if entries.len() >= MAX_LIST_ENTRIES {
            *truncated = true;
            return Ok(());
        }
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with(TEMP_PREFIX) {
            continue;
        }
        let rel = join_rel(prefix, &name);
        let file_type = item.file_type()?;
        if file_type.is_dir() {
            entries.push(ListEntry {
                path: rel.clone(),
                dir: true,
                bytes: 0,
            });
            if !is_ignored_dir(&name) && level < depth {
                list_dir(&item.path(), &rel, level + 1, depth, entries, truncated)?;
                if *truncated {
                    return Ok(());
                }
            }
        } else {
            let bytes = if file_type.is_file() {
                item.metadata().map(|m| m.len()).unwrap_or(0)
            } else {
                0
            };
            entries.push(ListEntry {
                path: rel,
                dir: false,
                bytes,
            });
        }
    }
    Ok(())
}

/// A shell-style glob as an anchored regex: `*` and `?` stay within one path segment,
/// `**` crosses segments, `{a,b}` alternates and `[...]` is a character class.
pub(crate) fn glob_regex(glob: &str) -> Result<Regex, ToolError> {
    let chars: Vec<char> = glob.chars().collect();
    let mut re = String::from("^");
    let mut braces = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '*' if chars.get(i + 1) == Some(&'*') => {
                i += 1;
                if chars.get(i + 1) == Some(&'/') {
                    i += 1;
                    re.push_str("(?:.*/)?");
                } else {
                    re.push_str(".*");
                }
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            '{' => {
                braces += 1;
                re.push_str("(?:");
            }
            '}' if braces > 0 => {
                braces -= 1;
                re.push(')');
            }
            ',' if braces > 0 => re.push('|'),
            '[' => {
                let close = chars[i + 1..].iter().position(|&ch| ch == ']');
                match close {
                    Some(len) if len > 0 => {
                        let body: String = chars[i + 1..i + 1 + len].iter().collect();
                        let body = body.replace('\\', "\\\\");
                        let body = body
                            .strip_prefix('!')
                            .map_or(body.clone(), |rest| format!("^{rest}"));
                        re.push('[');
                        re.push_str(&body);
                        re.push(']');
                        i += len + 1;
                    }
                    _ => re.push_str(&regex::escape("[")),
                }
            }
            other => re.push_str(&regex::escape(&other.to_string())),
        }
        i += 1;
    }
    if braces > 0 {
        return Err(tool_err(
            reason::INVALID_INPUT,
            format!("glob `{glob}` has an unclosed `{{`"),
        ));
    }
    re.push('$');
    Regex::new(&re).map_err(|e| tool_err(reason::INVALID_INPUT, format!("glob `{glob}`: {e}")))
}

pub fn search(
    root: &Path,
    pattern: &str,
    glob: Option<&str>,
    max_results: Option<u32>,
) -> Result<ToolResult, ToolError> {
    let re = RegexBuilder::new(pattern)
        .size_limit(1 << 20)
        .build()
        .map_err(|e| tool_err(reason::INVALID_INPUT, format!("pattern: {e}")))?;
    let glob = glob
        .filter(|g| !g.is_empty())
        .map(|g| glob_regex(g).map(|re| (re, g.contains('/'))))
        .transpose()?;
    let max = max_results
        .unwrap_or(DEFAULT_SEARCH_RESULTS)
        .clamp(1, MAX_SEARCH_RESULTS) as usize;
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut text_bytes = 0usize;
    let mut walker = WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .min_depth(1)
        .into_iter();
    'files: while let Some(entry) = walker.next() {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy();
        if entry.file_type().is_dir() {
            if is_ignored_dir(&name) {
                walker.skip_current_dir();
            }
            continue;
        }
        if !entry.file_type().is_file() || name.starts_with(TEMP_PREFIX) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy();
        if let Some((glob, whole_path)) = &glob {
            let subject = if *whole_path {
                rel.as_ref()
            } else {
                name.as_ref()
            };
            if !glob.is_match(subject) {
                continue;
            }
        }
        if entry.metadata().map(|m| m.len()).unwrap_or(u64::MAX) > SEARCH_MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if text.contains('\0') {
            continue;
        }
        for (index, line) in text.lines().enumerate() {
            if !re.is_match(line) {
                continue;
            }
            let line = utf8_head(line, SEARCH_LINE_BYTES);
            if matches.len() >= max
                || text_bytes + line.len() + rel.len() > limits::MAX_TOOL_TEXT_BYTES
            {
                truncated = true;
                break 'files;
            }
            text_bytes += line.len() + rel.len();
            matches.push(SearchMatch {
                path: rel.to_string(),
                line: index as u32 + 1,
                text: line.to_string(),
            });
        }
    }
    Ok(ToolResult::Matches { matches, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        (tmp, root)
    }

    fn reason_of(result: Result<ToolResult, ToolError>) -> String {
        result.unwrap_err().reason
    }

    #[test]
    fn paths_must_stay_inside_the_project() {
        let (tmp, root) = project();
        fs::write(tmp.path().join("secret.txt"), "outside").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.txt"), "inside").unwrap();
        std::os::unix::fs::symlink(tmp.path(), root.join("escape")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret.txt"), root.join("link.txt")).unwrap();

        for bad in ["../secret.txt", "src/../../secret.txt", "/etc/passwd"] {
            assert_eq!(
                reason_of(read(&root, bad, None, None)),
                reasons::PATH_OUTSIDE_PROJECT,
                "{bad}"
            );
        }
        assert_eq!(
            reason_of(read(&root, "escape/secret.txt", None, None)),
            reasons::PATH_OUTSIDE_PROJECT
        );
        assert_eq!(
            reason_of(read(&root, "link.txt", None, None)),
            reasons::PATH_OUTSIDE_PROJECT
        );
        assert_eq!(
            reason_of(write(&root, "escape/new.txt", "x", None)),
            reasons::PATH_OUTSIDE_PROJECT
        );
        assert!(!tmp.path().join("new.txt").exists());
        assert_eq!(
            reason_of(write(&root, "../new.txt", "x", None)),
            reasons::PATH_OUTSIDE_PROJECT
        );

        let abs = root.join("src/a.txt");
        let ok = read(&root, abs.to_str().unwrap(), None, None).unwrap();
        assert!(matches!(ok, ToolResult::File { ref path, .. } if path == "src/a.txt"));
        assert!(read(&root, "./src/a.txt", None, None).is_ok());
    }

    #[test]
    fn source_is_not_written_into_a_folder_that_is_never_saved() {
        let (_tmp, root) = project();
        for path in ["src/build/plan.ts", "dist/index.html", "coverage/a/b.txt"] {
            let err = write(&root, path, "x", None).unwrap_err();
            assert_eq!(err.reason, reasons::FILE_PATH_NOT_ALLOWED, "{path}");
            assert!(err.message.contains("never saved"), "{}", err.message);
            assert!(!root.join(path).exists());
        }
        // Generated files can be read and deleted, but not edited. A file may have the name.
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join("dist/a.txt"), "x").unwrap();
        let revision = revision_of(b"x");
        let change = [TextEdit {
            old: "x".into(),
            new: "y".into(),
            replace_all: false,
        }];
        assert_eq!(
            reason_of(edit(&root, "dist/a.txt", &revision, &change)),
            reasons::FILE_PATH_NOT_ALLOWED
        );
        read(&root, "dist/a.txt", None, None).unwrap();
        delete(&root, "dist/a.txt", &revision).unwrap();
        write(&root, "scripts/build", "x", None).unwrap();
    }

    #[test]
    fn read_pages_lines_and_reports_revisions() {
        let (_tmp, root) = project();
        let text: String = (1..=10).map(|i| format!("line {i}\r\n")).collect();
        fs::write(root.join("a.txt"), &text).unwrap();
        let ToolResult::File {
            content,
            revision,
            total_lines,
            first_line,
            truncated,
            ..
        } = read(&root, "a.txt", Some(3), Some(2)).unwrap()
        else {
            panic!()
        };
        assert_eq!(content, "line 3\r\nline 4\r\n");
        assert_eq!(revision, revision_of(text.as_bytes()));
        assert_eq!((total_lines, first_line, truncated), (10, 3, true));

        fs::write(root.join("bin.dat"), [0u8, 159, 146, 150]).unwrap();
        let err = read(&root, "bin.dat", None, None).unwrap_err();
        assert!(err.message.contains("binary"));
        let big = vec![b'a'; MAX_TEXT_FILE_BYTES as usize + 1];
        fs::write(root.join("big.txt"), big).unwrap();
        let err = read(&root, "big.txt", None, None).unwrap_err();
        assert!(err.message.contains("bytes"));
        assert_eq!(reason_of(read(&root, "missing", None, None)), "not_found");
    }

    #[test]
    fn revisions_guard_every_change() {
        let (_tmp, root) = project();
        let ToolResult::Written { revision, .. } = write(&root, "a.txt", "one\n", None).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            reason_of(write(&root, "a.txt", "two\n", None)),
            reasons::REVISION_MISMATCH
        );
        assert_eq!(
            reason_of(write(&root, "a.txt", "two\n", Some("sha256:00"))),
            reasons::REVISION_MISMATCH
        );
        assert_eq!(
            reason_of(edit(
                &root,
                "a.txt",
                "sha256:00",
                &[TextEdit {
                    old: "one".into(),
                    new: "two".into(),
                    replace_all: false
                }]
            )),
            reasons::REVISION_MISMATCH
        );
        assert_eq!(
            reason_of(delete(&root, "a.txt", "sha256:00")),
            reasons::REVISION_MISMATCH
        );
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "one\n");
        delete(&root, "a.txt", &revision).unwrap();
        assert!(!root.join("a.txt").exists());
    }

    #[test]
    fn edits_need_unique_matches_and_keep_crlf() {
        let (_tmp, root) = project();
        let ToolResult::Written { revision, .. } =
            write(&root, "a.txt", "a\r\nb\r\na\r\n", None).unwrap()
        else {
            panic!()
        };
        let err = edit(
            &root,
            "a.txt",
            &revision,
            &[
                TextEdit {
                    old: "b".into(),
                    new: "B".into(),
                    replace_all: false,
                },
                TextEdit {
                    old: "a".into(),
                    new: "x".into(),
                    replace_all: false,
                },
            ],
        )
        .unwrap_err();
        assert_eq!(err.reason, "invalid_input");
        assert!(err.message.contains("edit 1") && err.message.contains("2 times"));
        let err = edit(
            &root,
            "a.txt",
            &revision,
            &[TextEdit {
                old: "zzz".into(),
                new: "x".into(),
                replace_all: false,
            }],
        )
        .unwrap_err();
        assert!(err.message.contains("edit 0") && err.message.contains("0 matches"));
        assert_eq!(
            fs::read(root.join("a.txt")).unwrap(),
            b"a\r\nb\r\na\r\n".to_vec()
        );

        let ToolResult::Written { replacements, .. } = edit(
            &root,
            "a.txt",
            &revision,
            &[
                TextEdit {
                    old: "b\na".into(),
                    new: "b\nc\na".into(),
                    replace_all: false,
                },
                TextEdit {
                    old: "a".into(),
                    new: "z".into(),
                    replace_all: true,
                },
            ],
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(replacements, 3);
        assert_eq!(
            fs::read(root.join("a.txt")).unwrap(),
            b"z\r\nb\r\nc\r\nz\r\n".to_vec()
        );
    }

    #[test]
    fn list_and_search_skip_ignored_directories() {
        let (_tmp, root) = project();
        fs::create_dir_all(root.join("src/deep/deeper")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("src/app.ts"), "const needle = 1;\n").unwrap();
        fs::write(root.join("src/deep/deeper/x.py"), "needle = 2\n").unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "needle\n").unwrap();
        fs::write(root.join("README.md"), "no match\n").unwrap();

        let ToolResult::Listing { entries, truncated } = list(&root, "", None).unwrap() else {
            panic!()
        };
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert!(!truncated);
        assert_eq!(
            paths,
            ["README.md", "node_modules", "src", "src/app.ts", "src/deep"]
        );

        let ToolResult::Matches { matches, .. } = search(&root, "needle", None, None).unwrap()
        else {
            panic!()
        };
        let found: Vec<(&str, u32)> = matches.iter().map(|m| (m.path.as_str(), m.line)).collect();
        assert_eq!(found, [("src/app.ts", 1), ("src/deep/deeper/x.py", 1)]);

        let ToolResult::Matches { matches, .. } =
            search(&root, "needle", Some("*.py"), None).unwrap()
        else {
            panic!()
        };
        assert_eq!(matches.len(), 1);
        let ToolResult::Matches { matches, .. } =
            search(&root, "needle", Some("src/*.{ts,tsx}"), None).unwrap()
        else {
            panic!()
        };
        assert_eq!(matches[0].path, "src/app.ts");
        assert_eq!(reason_of(search(&root, "(", None, None)), "invalid_input");
    }

    #[test]
    fn globs_translate_to_anchored_regexes() {
        let re = glob_regex("src/**/*.ts").unwrap();
        assert!(re.is_match("src/a.ts"));
        assert!(re.is_match("src/x/y/a.ts"));
        assert!(!re.is_match("lib/a.ts"));
        let re = glob_regex("[!a]?.md").unwrap();
        assert!(re.is_match("bc.md"));
        assert!(!re.is_match("ab.md"));
    }
}
