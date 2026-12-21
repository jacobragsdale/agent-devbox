//! Git object IDs computed without a repository.
//!
//! `GitHubHost` uses these to ask whether the commit a spec describes already exists
//! before uploading anything, so a retried save sends no blobs. The local host's tests
//! check them against `git` itself.

use std::collections::BTreeMap;

use sha1::{Digest, Sha1};

use crate::host::{Signature, SourceError};
pub use crate::memory::git_blob_id;

/// Mode written in a tree entry: `100755` for an executable file, else `100644`.
pub fn file_mode(executable: bool) -> &'static str {
    if executable {
        "100755"
    } else {
        "100644"
    }
}

/// True for a lowercase hexadecimal SHA-1 or SHA-256 object ID.
pub fn is_object_id(id: &str) -> bool {
    (id.len() == 40 || id.len() == 64)
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn require_object_id(id: &str, what: &str) -> Result<(), SourceError> {
    if is_object_id(id) {
        Ok(())
    } else {
        Err(SourceError::Invalid(format!(
            "{what} `{}` is not an object ID",
            truncate(id, 80)
        )))
    }
}

/// Branch names this crate accepts. Narrower than Git's rules on purpose: a name goes
/// into URL paths and command arguments, so anything unusual is refused.
pub fn is_valid_branch(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("/.")
}

pub(crate) fn require_branch(name: &str) -> Result<(), SourceError> {
    if is_valid_branch(name) {
        Ok(())
    } else {
        Err(SourceError::Invalid(format!(
            "`{}` is not an accepted branch name",
            truncate(name, 80)
        )))
    }
}

/// Characters that Git would strip or that would corrupt a commit header.
pub(crate) fn require_signature(sig: &Signature) -> Result<(), SourceError> {
    let bad = |s: &str| {
        s.trim().is_empty() || s.chars().any(|c| matches!(c, '<' | '>') || c.is_control())
    };
    if bad(&sig.name) || bad(&sig.email) {
        return Err(SourceError::Invalid(
            "author name and email must be non-empty and contain no `<`, `>` or control characters"
                .into(),
        ));
    }
    Ok(())
}

pub(crate) fn truncate(text: &str, max: usize) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    if clean.len() <= max {
        return clean;
    }
    let mut end = max;
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &clean[..end])
}

fn object_id(kind: &str, body: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(format!("{kind} {}\0", body.len()).as_bytes());
    h.update(body);
    hex::encode(h.finalize())
}

enum Node {
    File { executable: bool, id: Vec<u8> },
    Dir(BTreeMap<String, Node>),
}

/// ID of the root tree holding `entries` (`(path, executable, blob ID)`), nesting
/// directories as Git does. Refuses duplicate paths and a path that is both a file and
/// a directory.
pub fn tree_id<'a, I>(entries: I) -> Result<String, SourceError>
where
    I: IntoIterator<Item = (&'a str, bool, &'a str)>,
{
    let mut root = BTreeMap::new();
    for (path, executable, blob) in entries {
        require_object_id(blob, "blob")?;
        if blob.len() != 40 {
            return Err(SourceError::Invalid(
                "only SHA-1 repositories are supported".into(),
            ));
        }
        let id = hex::decode(blob).map_err(|_| SourceError::Invalid("bad blob ID".into()))?;
        let segments: Vec<&str> = path.split('/').collect();
        if segments.iter().any(|s| s.is_empty()) {
            return Err(SourceError::Invalid(format!(
                "bad path `{}`",
                truncate(path, 120)
            )));
        }
        let mut dir = &mut root;
        for seg in &segments[..segments.len() - 1] {
            let node = dir
                .entry((*seg).to_string())
                .or_insert_with(|| Node::Dir(BTreeMap::new()));
            dir = match node {
                Node::Dir(children) => children,
                Node::File { .. } => {
                    return Err(SourceError::Invalid(format!(
                        "`{}` is both a file and a directory",
                        truncate(path, 120)
                    )))
                }
            };
        }
        let name = segments[segments.len() - 1].to_string();
        if dir.contains_key(&name) {
            return Err(SourceError::Invalid(format!(
                "duplicate or conflicting path `{}`",
                truncate(path, 120)
            )));
        }
        dir.insert(name, Node::File { executable, id });
    }
    Ok(hash_dir(&root))
}

fn hash_dir(dir: &BTreeMap<String, Node>) -> String {
    // Git orders a subtree as if its name ended in `/`.
    let mut rows: Vec<(Vec<u8>, &str, &str, Vec<u8>)> = dir
        .iter()
        .map(|(name, node)| match node {
            Node::File { executable, id } => (
                name.as_bytes().to_vec(),
                file_mode(*executable),
                name.as_str(),
                id.clone(),
            ),
            Node::Dir(children) => {
                let mut key = name.as_bytes().to_vec();
                key.push(b'/');
                let id = hex::decode(hash_dir(children)).unwrap_or_default();
                (key, "40000", name.as_str(), id)
            }
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut body = Vec::new();
    for (_, mode, name, id) in rows {
        body.extend_from_slice(mode.as_bytes());
        body.push(b' ');
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&id);
    }
    object_id("tree", &body)
}

/// ID of the commit Git writes for this tree, parent, author (also the committer),
/// UTC timestamp in seconds and message, taken verbatim.
pub fn commit_id(
    tree: &str,
    parent: Option<&str>,
    author: &Signature,
    timestamp: i64,
    message: &str,
) -> String {
    let mut body = format!("tree {tree}\n");
    if let Some(parent) = parent {
        body.push_str(&format!("parent {parent}\n"));
    }
    let ident = format!("{} <{}> {timestamp} +0000", author.name, author.email);
    body.push_str(&format!("author {ident}\ncommitter {ident}\n\n{message}"));
    object_id("commit", body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_tree_and_known_blob_match_git() {
        assert_eq!(
            tree_id(std::iter::empty()).unwrap(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(
            git_blob_id(b"hello"),
            "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
        );
    }

    #[test]
    fn nested_tree_matches_git() {
        // `git update-index --index-info` + `write-tree` over the same two entries.
        let a = git_blob_id(b"hello");
        let b = git_blob_id(b"#!/bin/sh\n");
        let id = tree_id([
            ("src/a.txt", false, a.as_str()),
            ("run.sh", true, b.as_str()),
        ])
        .unwrap();
        assert_eq!(id, "8e11171991ccf464ccd1a74e671a8bd2c45ddd94");
    }

    #[test]
    fn conflicting_paths_are_refused() {
        let a = git_blob_id(b"x");
        assert!(tree_id([("a", false, a.as_str()), ("a/b", false, a.as_str())]).is_err());
        assert!(tree_id([("a/b", false, a.as_str()), ("a", false, a.as_str())]).is_err());
        assert!(tree_id([("a", false, a.as_str()), ("a", true, a.as_str())]).is_err());
    }

    #[test]
    fn branch_names_are_narrow() {
        for good in ["draft", "main", "feature/x-1", "v1.2"] {
            assert!(is_valid_branch(good), "{good}");
        }
        for bad in [
            "", "-x", "/x", "x/", "a..b", "a//b", "x.lock", "a b", "a/.b", "x~1", "a:b",
        ] {
            assert!(!is_valid_branch(bad), "{bad}");
        }
    }
}
