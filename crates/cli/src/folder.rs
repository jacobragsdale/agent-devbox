//! An app's folder on the builder's computer: what belongs in a save, what changed since the
//! last one, and how newer saved work is brought in without losing anyone's changes.
//!
//! `.adb/app.json` says which app the folder is, which saved version it was last in step
//! with, and which files the platform keeps. It holds no credential, and the server address
//! in it is only compared with the configured one: sign-in never goes to an address that a
//! folder names.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use agent_devbox_protocol::{
    is_at_or_below, is_valid_project_path, limits, reasons, ErrorCode, RejectedFile, SaveRequest,
    SourceFile, SourceSnapshot, DEPENDENCY_FILES, REFERENCE_DIR, SAVE_IGNORED_DIRS,
};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{CliError, CliResult};

pub const STATE_DIR: &str = ".adb";
const STATE_FILE: &str = "app.json";
const SCREENSHOT_FILE: &str = "screenshot.png";
/// Files an operating system leaves behind. Skipped without a word.
const JUNK: &[&str] = &[".ds_store", "thumbs.db", "desktop.ini"];

/// A save whose answer has not been seen yet. Sending its ID again never saves twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSave {
    pub request_id: String,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderState {
    pub app_id: String,
    pub slug: String,
    pub name: String,
    pub server: String,
    /// The saved version these files are based on.
    pub commit: String,
    /// SHA-256 of each file as that version has it.
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub executable: BTreeSet<String>,
    /// Files the platform keeps and this folder does not hold.
    #[serde(default)]
    pub managed: BTreeSet<String>,
    /// What the platform put below `reference/`. Any other file there is the builder's own.
    #[serde(default)]
    pub reference: BTreeSet<String>,
    /// Files a pull could not combine by itself.
    #[serde(default)]
    pub conflicts: BTreeSet<String>,
    #[serde(default)]
    pub pending: Option<PendingSave>,
}

/// Something in the folder that is not part of the app, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeftOut {
    pub path: String,
    pub why: String,
}

/// What a save would send.
#[derive(Debug, Default)]
pub struct Collected {
    pub files: BTreeMap<String, Vec<u8>>,
    /// Told to the server, which keeps the last saved version of each.
    pub skipped: Vec<RejectedFile>,
    pub left_out: Vec<LeftOut>,
}

fn io(what: &str, path: &Path, err: impl std::fmt::Display) -> CliError {
    CliError::new(
        ErrorCode::RuntimeError,
        format!("could not {what} `{}`: {err}", path.display()),
    )
}

pub fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Text as the app stores it: UTF-8 without a byte order mark, lines ending in `\n`. Windows
/// editors and PowerShell write other forms, which would make every line look changed.
pub fn normalize(bytes: Vec<u8>) -> Vec<u8> {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|c| unit(*c)).collect();
        String::from_utf16(&units).ok()
    };
    let text = match bytes.as_slice() {
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => std::str::from_utf8(rest).ok().map(str::to_string),
        all => std::str::from_utf8(all).ok().map(str::to_string),
    };
    match text {
        Some(text) if !text.contains('\0') => text.replace("\r\n", "\n").into_bytes(),
        _ => bytes,
    }
}

fn is_dependency_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    DEPENDENCY_FILES.contains(&name.as_str())
}

impl FolderState {
    /// The app folder that holds `start`, if any.
    pub fn find(start: &Path) -> CliResult<Option<(PathBuf, Self)>> {
        for dir in start.ancestors() {
            let path = dir.join(STATE_DIR).join(STATE_FILE);
            if !path.is_file() {
                continue;
            }
            let raw = fs::read_to_string(&path).map_err(|e| io("read", &path, e))?;
            let state = serde_json::from_str(&raw).map_err(|e| {
                CliError::with_hint(
                    ErrorCode::RuntimeError,
                    format!("`{}` is damaged: {e}", path.display()),
                    "Get the app again into a new folder with `agent-devbox pull <app> --folder <new folder>`, then copy your changes over.",
                )
            })?;
            return Ok(Some((dir.to_path_buf(), state)));
        }
        Ok(None)
    }

    pub fn save(&self, root: &Path) -> CliResult<()> {
        let dir = root.join(STATE_DIR);
        fs::create_dir_all(&dir).map_err(|e| io("create", &dir, e))?;
        let path = dir.join(STATE_FILE);
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| CliError::new(ErrorCode::Internal, e.to_string()))?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| io("write", &path, e))?;
        std::io::Write::write_all(&mut tmp, text.as_bytes()).map_err(|e| io("write", &path, e))?;
        tmp.persist(&path)
            .map_err(|e| io("write", &path, e.error))?;
        Ok(())
    }

    /// Reads the folder and sorts what it finds.
    pub fn collect(&self, root: &Path) -> CliResult<Collected> {
        let mut out = Collected::default();
        let mut walker = walkdir::WalkDir::new(root)
            .follow_links(false)
            .min_depth(1)
            .sort_by_file_name()
            .into_iter();
        while let Some(entry) = walker.next() {
            let entry = entry.map_err(|e| {
                CliError::new(
                    ErrorCode::RuntimeError,
                    format!("could not read the folder: {e}"),
                )
            })?;
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_ascii_lowercase();
            let rel = entry
                .path()
                .strip_prefix(root)
                .unwrap_or(entry.path())
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let kind = entry.file_type();
            if kind.is_dir() {
                if lower == STATE_DIR || SAVE_IGNORED_DIRS.contains(&lower.as_str()) {
                    walker.skip_current_dir();
                }
                match lower.as_str() {
                    "node_modules" | ".venv" | "venv" => out.left_out.push(LeftOut {
                        path: format!("{rel}/"),
                        why: "the app runs on the server, which has its packages; you can delete this folder".into(),
                    }),
                    ".git" => out.left_out.push(LeftOut {
                        path: format!("{rel}/"),
                        why: "every push is already saved with its history; Git is not needed here".into(),
                    }),
                    _ => {}
                }
                continue;
            }
            if JUNK.contains(&lower.as_str()) {
                continue;
            }
            let mut skip = |reason: &str, detail: String| {
                out.skipped.push(RejectedFile {
                    path: rel.clone(),
                    reason: reason.into(),
                    detail,
                    line: None,
                });
            };
            if let Some(guide) = rel
                .strip_prefix(REFERENCE_DIR)
                .and_then(|r| r.strip_prefix('/'))
            {
                if !self.reference.contains(guide) {
                    out.left_out.push(LeftOut {
                        path: rel,
                        why: "this folder is for the platform's guides and is not saved; move the file elsewhere if the app needs it".into(),
                    });
                }
            } else if self.managed.contains(&rel) {
                out.left_out.push(LeftOut {
                    path: rel,
                    why: "the platform keeps this file and changes to it do nothing; you can delete it".into(),
                });
            } else if is_dependency_file(&rel) && !self.files.contains_key(&rel) {
                out.left_out.push(LeftOut {
                    path: rel,
                    why: "packages are fixed and cannot be added; use what the app already has, and delete this file".into(),
                });
            } else if !kind.is_file() {
                skip(
                    reasons::FILE_PATH_NOT_ALLOWED,
                    "links and special files are not saved".into(),
                );
            } else if !is_valid_project_path(&rel) {
                skip(
                    reasons::FILE_PATH_NOT_ALLOWED,
                    "this name cannot be saved; rename the file".into(),
                );
            } else {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if size > limits::MAX_SAVE_FILE_BYTES as u64 {
                    skip(
                        reasons::FILE_TOO_LARGE,
                        format!(
                            "{size} bytes; a file may have at most {}",
                            limits::MAX_SAVE_FILE_BYTES
                        ),
                    );
                    continue;
                }
                let bytes = fs::read(entry.path()).map_err(|e| io("read", entry.path(), e))?;
                out.files.insert(rel, normalize(bytes));
            }
        }
        Ok(out)
    }

    /// Paths that differ from the saved version, in words an agent can repeat.
    pub fn changes(&self, now: &Collected) -> Vec<String> {
        let mut out = Vec::new();
        for (path, bytes) in &now.files {
            match self.files.get(path) {
                None => out.push(format!("new: {path}")),
                Some(old) if *old != sha(bytes) => out.push(format!("changed: {path}")),
                Some(_) => {}
            }
        }
        for path in self.files.keys() {
            let skipped = now.skipped.iter().any(|s| is_at_or_below(path, &s.path));
            if !now.files.contains_key(path) && !skipped {
                out.push(format!("deleted: {path}"));
            }
        }
        out
    }

    pub fn save_request(
        &self,
        request_id: &str,
        now: &Collected,
        message: Option<String>,
    ) -> SaveRequest {
        SaveRequest {
            request_id: request_id.into(),
            message,
            expected_parent: self.commit.clone(),
            files: now
                .files
                .iter()
                .map(|(path, bytes)| SourceFile {
                    path: path.clone(),
                    executable: self.executable.contains(path),
                    content_b64: STANDARD.encode(bytes),
                })
                .collect(),
            skipped: now.skipped.clone(),
        }
    }

    /// Takes a saved version as the base without touching any file.
    pub fn rebase_on(&mut self, saved: &SourceSnapshot) -> CliResult<()> {
        let files = decode(&saved.files)?;
        rebase(self, saved, &files);
        self.pending = None;
        Ok(())
    }

    /// Takes `commit` as the new base after it was saved from `now`. Files the server did
    /// not take keep their old base, so they still count as changed.
    pub fn saved_as(&mut self, commit: &str, now: &Collected, rejected: &[RejectedFile]) {
        let refused = |path: &str| rejected.iter().any(|r| is_at_or_below(path, &r.path));
        self.files
            .retain(|path, _| now.files.contains_key(path) || refused(path));
        for (path, bytes) in now.files.iter().filter(|(path, _)| !refused(path)) {
            self.files.insert(path.clone(), sha(bytes));
        }
        self.commit = commit.to_string();
        self.conflicts.clear();
        self.pending = None;
    }

    /// Conflict marks a pull left that are still there.
    pub fn unresolved(&self, now: &Collected) -> Vec<String> {
        self.conflicts
            .iter()
            .filter(|path| {
                now.files.get(*path).is_some_and(|bytes| {
                    String::from_utf8_lossy(bytes)
                        .lines()
                        .any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> "))
                })
            })
            .cloned()
            .collect()
    }
}

/// One digest for the collected files, to tell a repeated push from a changed one.
pub fn digest(now: &Collected) -> String {
    let mut h = Sha256::new();
    for (path, bytes) in &now.files {
        h.update(format!("{} {path}\n", sha(bytes)));
    }
    for s in &now.skipped {
        h.update(format!("skipped {}\n", s.path));
    }
    hex::encode(h.finalize())
}

pub fn decode(files: &[SourceFile]) -> CliResult<BTreeMap<String, Vec<u8>>> {
    files
        .iter()
        .map(|f| {
            let safe = is_valid_project_path(&f.path) && !f.path.contains(':');
            let bytes = STANDARD.decode(&f.content_b64);
            match bytes {
                Ok(bytes) if safe => Ok((f.path.clone(), bytes)),
                _ => Err(CliError::new(
                    ErrorCode::RuntimeError,
                    format!(
                        "the server sent a file this computer cannot hold: `{}`",
                        f.path
                    ),
                )),
            }
        })
        .collect()
}

/// `path` below `root`, refusing to go through a link that leads elsewhere.
fn place(root: &Path, path: &str) -> CliResult<PathBuf> {
    let mut at = root.to_path_buf();
    for part in path.split('/') {
        at.push(part);
        if fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(CliError::new(
                ErrorCode::RuntimeError,
                format!(
                    "`{}` is a link, so nothing was written through it",
                    at.display()
                ),
            ));
        }
    }
    Ok(at)
}

fn write(root: &Path, path: &str, bytes: &[u8]) -> CliResult<()> {
    let at = place(root, path)?;
    if let Some(parent) = at.parent() {
        fs::create_dir_all(parent).map_err(|e| io("create", parent, e))?;
    }
    fs::write(&at, bytes).map_err(|e| io("write", &at, e))
}

fn remove(root: &Path, path: &str) -> CliResult<()> {
    let at = place(root, path)?;
    fs::remove_file(&at).map_err(|e| io("delete", &at, e))?;
    // Folders this leaves empty go too. `remove_dir` refuses one that is not empty.
    let mut dir = at.parent();
    while let Some(d) = dir.filter(|d| *d != root) {
        if fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
    Ok(())
}

pub fn write_screenshot(root: &Path, png: &[u8]) -> CliResult<PathBuf> {
    let path = root.join(STATE_DIR).join(SCREENSHOT_FILE);
    fs::write(&path, png).map_err(|e| io("write", &path, e))?;
    Ok(path)
}

/// Replaces the platform's guides in `reference/` with those it sent now.
fn write_reference(root: &Path, state: &mut FolderState, files: &[SourceFile]) -> CliResult<()> {
    if files.is_empty() {
        return Ok(());
    }
    let files = decode(files)?;
    for old in state.reference.iter().filter(|p| !files.contains_key(*p)) {
        let path = format!("{REFERENCE_DIR}/{old}");
        if place(root, &path)?.is_file() {
            remove(root, &path)?;
        }
    }
    for (path, bytes) in &files {
        write(root, &format!("{REFERENCE_DIR}/{path}"), bytes)?;
    }
    state.reference = files.into_keys().collect();
    Ok(())
}

/// Fills an empty folder with a saved version.
pub fn write_new(root: &Path, state: &mut FolderState, snapshot: &SourceSnapshot) -> CliResult<()> {
    let files = decode(&snapshot.files)?;
    for (path, bytes) in &files {
        write(root, path, bytes)?;
    }
    write_reference(root, state, &snapshot.reference)?;
    rebase(state, snapshot, &files);
    state.save(root)
}

fn rebase(state: &mut FolderState, snapshot: &SourceSnapshot, files: &BTreeMap<String, Vec<u8>>) {
    state.commit = snapshot.commit.clone();
    state.managed = snapshot.managed.iter().cloned().collect();
    state.executable = snapshot
        .files
        .iter()
        .filter(|f| f.executable)
        .map(|f| f.path.clone())
        .collect();
    // As a push would see them, so an untouched file never counts as changed.
    state.files = files
        .iter()
        .map(|(path, bytes)| (path.clone(), sha(&normalize(bytes.clone()))))
        .collect();
}

/// What a pull did to the folder.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Merged {
    /// Files that now have the newer saved content.
    pub updated: Vec<String>,
    /// Files changed here and there, combined line by line.
    pub combined: Vec<String>,
    /// Files with both versions between conflict marks.
    pub conflicts: Vec<String>,
    /// Files where only one side could be kept, and which.
    pub notes: Vec<String>,
}

/// Brings the newer saved version into a folder that may have changes of its own. Whatever
/// was changed only here stays, and nothing changed here is ever thrown away.
pub fn merge(
    root: &Path,
    state: &mut FolderState,
    base: &SourceSnapshot,
    theirs: &SourceSnapshot,
) -> CliResult<Merged> {
    let now = state.collect(root)?;
    let base = decode(&base.files)?;
    let new = decode(&theirs.files)?;
    let mut out = Merged::default();
    let mut conflicts: BTreeSet<String> = state.unresolved(&now).into_iter().collect();
    let paths: BTreeSet<&String> = base
        .keys()
        .chain(new.keys())
        .chain(now.files.keys())
        .collect();
    for path in paths {
        let was = base.get(path).map(|b| normalize(b.clone()));
        let there = new.get(path).map(|b| normalize(b.clone()));
        let here = now.files.get(path).cloned();
        if here == there || there == was {
            continue;
        }
        // It is on this computer in a form no save takes, such as too large. No saved
        // version has it, so nothing may be written over it.
        if let Some(s) = now.skipped.iter().find(|s| is_at_or_below(path, &s.path)) {
            out.notes.push(format!(
                "{path}: changed in the saved version, but yours was never saved ({}) and was kept",
                s.detail
            ));
            continue;
        }
        if here == was {
            match &there {
                Some(bytes) => write(root, path, bytes)?,
                None => remove(root, path)?,
            }
            out.updated.push(path.clone());
            continue;
        }
        // Changed on both sides, each differently.
        match (here, there) {
            (Some(here), Some(there)) => {
                let texts = (String::from_utf8(here), String::from_utf8(there));
                let (Ok(here), Ok(there)) = texts else {
                    out.notes.push(format!(
                        "{path}: changed in both places and not text; yours was kept"
                    ));
                    continue;
                };
                let was = was
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default();
                match diffy::merge(&was, &here, &there) {
                    Ok(text) => {
                        write(root, path, text.as_bytes())?;
                        out.combined.push(path.clone());
                    }
                    Err(text) => {
                        write(root, path, text.as_bytes())?;
                        out.conflicts.push(path.clone());
                        conflicts.insert(path.clone());
                    }
                }
            }
            (None, Some(there)) => {
                write(root, path, &there)?;
                out.notes.push(format!(
                    "{path}: deleted here but changed in the saved version; the saved one is back"
                ));
            }
            (Some(_), None) => out.notes.push(format!(
                "{path}: changed here but deleted in the saved version; yours was kept"
            )),
            (None, None) => {}
        }
    }
    write_reference(root, state, &theirs.reference)?;
    rebase(state, theirs, &new);
    state.conflicts = conflicts;
    state.pending = None;
    state.save(root)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(commit: &str, files: &[(&str, &str)]) -> SourceSnapshot {
        SourceSnapshot {
            commit: commit.into(),
            tree_digest: String::new(),
            files: files
                .iter()
                .map(|(path, text)| SourceFile {
                    path: (*path).into(),
                    executable: false,
                    content_b64: STANDARD.encode(text),
                })
                .collect(),
            managed: vec!["frontend/package.json".into()],
            reference: vec![],
        }
    }

    fn state() -> FolderState {
        FolderState {
            app_id: "k3x9q2m7a1bc".into(),
            slug: "tracker".into(),
            name: "Tracker".into(),
            server: "https://devbox.example.com/".into(),
            commit: String::new(),
            files: BTreeMap::new(),
            executable: BTreeSet::new(),
            managed: BTreeSet::new(),
            reference: BTreeSet::new(),
            conflicts: BTreeSet::new(),
            pending: None,
        }
    }

    fn folder(base: &SourceSnapshot) -> (tempfile::TempDir, FolderState) {
        let dir = tempfile::tempdir().unwrap();
        let mut st = state();
        write_new(dir.path(), &mut st, base).unwrap();
        (dir, st)
    }

    fn put(dir: &tempfile::TempDir, path: &str, text: &str) {
        write(dir.path(), path, text.as_bytes()).unwrap();
    }

    fn read(dir: &tempfile::TempDir, path: &str) -> String {
        fs::read_to_string(dir.path().join(path)).unwrap()
    }

    #[test]
    fn a_pull_never_writes_over_a_file_that_was_never_saved() {
        let base = snap("one", &[("data.csv", "a"), ("page.tsx", "1")]);
        let (dir, mut st) = folder(&base);
        let big = "x".repeat(limits::MAX_SAVE_FILE_BYTES + 1);
        put(&dir, "data.csv", &big);
        let theirs = snap("two", &[("data.csv", "b"), ("page.tsx", "2")]);
        let merged = merge(dir.path(), &mut st, &base, &theirs).unwrap();
        assert_eq!(read(&dir, "data.csv"), big);
        assert_eq!(read(&dir, "page.tsx"), "2");
        assert!(merged.notes[0].contains("yours was never saved"));
    }

    #[test]
    fn only_the_platforms_own_guides_are_replaced() {
        let guide = |name: &str| SourceFile {
            path: name.into(),
            executable: false,
            content_b64: STANDARD.encode("guide"),
        };
        let mut base = snap("one", &[("page.tsx", "1")]);
        base.reference = vec![guide("old.md"), guide("ui/kept.md")];
        let (dir, mut st) = folder(&base);
        put(&dir, "reference/notes.md", "mine");
        let now = st.collect(dir.path()).unwrap();
        let left: Vec<_> = now.left_out.iter().map(|l| l.path.as_str()).collect();
        assert_eq!(left, ["reference/notes.md"]);
        assert!(!now.files.keys().any(|p| p.starts_with("reference")));

        let mut theirs = snap("two", &[("page.tsx", "2")]);
        theirs.reference = vec![guide("ui/kept.md"), guide("new.md")];
        merge(dir.path(), &mut st, &base, &theirs).unwrap();
        assert_eq!(read(&dir, "reference/notes.md"), "mine");
        assert_eq!(read(&dir, "reference/new.md"), "guide");
        assert!(!dir.path().join("reference/old.md").exists());
    }

    #[test]
    fn a_fresh_folder_has_no_changes_and_knows_its_app_from_below() {
        let (dir, st) = folder(&snap(
            "c1",
            &[("a/b.txt", "one\r\n"), ("PROJECT.md", "x\n")],
        ));
        assert_eq!(
            st.changes(&st.collect(dir.path()).unwrap()),
            Vec::<String>::new()
        );
        let (root, found) = FolderState::find(&dir.path().join("a")).unwrap().unwrap();
        assert_eq!((root.as_path(), found.commit.as_str()), (dir.path(), "c1"));
    }

    #[test]
    fn windows_text_is_not_a_change() {
        let (dir, st) = folder(&snap("c1", &[("a.txt", "one\ntwo \u{e9}\n")]));
        let utf16: Vec<u8> = std::iter::once(0xfeff_u16)
            .chain("one\r\ntwo \u{e9}\r\n".encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        for bytes in [
            "one\r\ntwo \u{e9}\r\n".as_bytes(),
            "\u{feff}one\ntwo \u{e9}\n".as_bytes(),
            &utf16,
        ] {
            fs::write(dir.path().join("a.txt"), bytes).unwrap();
            assert!(
                st.changes(&st.collect(dir.path()).unwrap()).is_empty(),
                "{bytes:?}"
            );
        }
        assert_eq!(
            normalize(vec![0x89, b'P', 0, b'\r', b'\n']),
            [0x89, b'P', 0, b'\r', b'\n']
        );
    }

    #[test]
    fn what_is_not_the_app_is_named_and_left_out() {
        let (dir, st) = folder(&snap("c1", &[("a.txt", "one\n")]));
        for path in [
            "frontend/package.json",
            "requirements.txt",
            "node_modules/x/i.js",
            "reference/r.md",
            ".DS_Store",
            "b.txt",
        ] {
            put(&dir, path, "x");
        }
        put(
            &dir,
            "big.csv",
            &"x".repeat(limits::MAX_SAVE_FILE_BYTES + 1),
        );
        let now = st.collect(dir.path()).unwrap();
        assert_eq!(now.files.keys().collect::<Vec<_>>(), ["a.txt", "b.txt"]);
        let left: Vec<&str> = now.left_out.iter().map(|l| l.path.as_str()).collect();
        assert_eq!(
            left,
            [
                "frontend/package.json",
                "node_modules/",
                "reference/r.md",
                "requirements.txt"
            ]
        );
        assert_eq!(now.skipped[0].path, "big.csv");
    }

    #[test]
    fn a_pull_keeps_changes_from_both_sides() {
        let base = snap(
            "c1",
            &[
                ("a.txt", "1\n2\n3\n4\n5\n"),
                ("b.txt", "b\n"),
                ("gone.txt", "g\n"),
                ("mine.txt", "m\n"),
            ],
        );
        let (dir, mut st) = folder(&base);
        put(&dir, "a.txt", "ONE\n2\n3\n4\n5\n");
        put(&dir, "mine.txt", "mine\n");
        put(&dir, "new.txt", "new\n");
        let theirs = snap(
            "c2",
            &[
                ("a.txt", "1\n2\n3\n4\nFIVE\n"),
                ("b.txt", "bb\n"),
                ("mine.txt", "m\n"),
                ("added.txt", "+\n"),
            ],
        );
        let done = merge(dir.path(), &mut st, &base, &theirs).unwrap();
        assert_eq!(read(&dir, "a.txt"), "ONE\n2\n3\n4\nFIVE\n");
        assert_eq!(read(&dir, "b.txt"), "bb\n");
        assert_eq!(read(&dir, "mine.txt"), "mine\n");
        assert!(!dir.path().join("gone.txt").exists());
        assert_eq!(done.combined, ["a.txt"]);
        assert_eq!(done.updated, ["added.txt", "b.txt", "gone.txt"]);
        let now = st.collect(dir.path()).unwrap();
        assert_eq!(
            st.changes(&now),
            ["changed: a.txt", "changed: mine.txt", "new: new.txt"]
        );
        assert_eq!(st.commit, "c2");
    }

    #[test]
    fn a_real_conflict_is_marked_and_has_to_be_settled() {
        let base = snap("c1", &[("a.txt", "one\n")]);
        let (dir, mut st) = folder(&base);
        put(&dir, "a.txt", "mine\n");
        let done = merge(
            dir.path(),
            &mut st,
            &base,
            &snap("c2", &[("a.txt", "theirs\n")]),
        )
        .unwrap();
        assert_eq!(done.conflicts, ["a.txt"]);
        let text = read(&dir, "a.txt");
        assert!(text.contains("mine") && text.contains("theirs"), "{text}");
        assert_eq!(st.unresolved(&st.collect(dir.path()).unwrap()), ["a.txt"]);
        put(&dir, "a.txt", "both\n");
        assert!(st.unresolved(&st.collect(dir.path()).unwrap()).is_empty());
    }

    #[test]
    fn a_refused_file_still_counts_as_changed_after_a_save() {
        let (dir, mut st) = folder(&snap("c1", &[("a.txt", "one\n"), ("b.txt", "b\n")]));
        put(&dir, "a.txt", "two\n");
        put(&dir, "b.txt", "secret\n");
        let now = st.collect(dir.path()).unwrap();
        let refused = [RejectedFile {
            path: "b.txt".into(),
            reason: reasons::FILE_SECRET.into(),
            detail: String::new(),
            line: None,
        }];
        st.saved_as("c2", &now, &refused);
        assert_eq!(st.changes(&now), ["changed: b.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_written_through_a_link() {
        let base = snap("c1", &[("a/b.txt", "one\n")]);
        let (dir, mut st) = folder(&base);
        let outside = tempfile::tempdir().unwrap();
        fs::remove_dir_all(dir.path().join("a")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("a")).unwrap();
        let theirs = snap("c2", &[("a/b.txt", "two\n")]);
        let merged = merge(dir.path(), &mut st, &base, &theirs).unwrap();
        assert!(merged.notes[0].starts_with("a/b.txt: "));
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }
}
