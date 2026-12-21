//! [`SourceHost`] over bare Git repositories in one directory, for the home lab.
//!
//! Layout under the host directory:
//!
//! ```text
//! repos/<id>.git                  bare repository
//! repos/<id>.json                 RepoRef (the stamp; a repository without one does not exist)
//! next-id, next-run-id            counters
//! builds/<release_id>/request.json  LocalBuildRequest, written once by dispatch_build
//! builds/<release_id>/launched      written after the build command was started
//! builds/<release_id>/status.json   LocalBuildStatus, written by the build
//! builds/<release_id>/image.tar, evidence.json, build.log
//! home/, tmp/                     HOME for git, scratch index files
//! ```
//!
//! Everything is on disk, so a server killed between a ref update and its database write
//! finds the same state when it restarts. Git runs with a scrubbed environment and never
//! through a shell, and so does the build command.
//!
//! A commit's listing is cached (one `git ls-tree` per commit) and files are read through
//! one long-lived `git cat-file --batch` per repository, so reading a whole commit starts
//! at most three processes, not two per file.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use agent_devbox_protocol::{is_valid_project_path, stamps};
use async_trait::async_trait;
use chrono::DateTime;
use serde::{Deserialize, Serialize};

use crate::host::*;
use crate::objects::{
    file_mode, git_blob_id, is_object_id, require_branch, require_object_id, require_signature,
    tree_id, truncate,
};
use crate::tree_cache::{self, Tree, TreeCache, MAX_CACHED_TREE_ENTRIES};

pub const BUILD_REQUEST_FILE: &str = "request.json";
pub const BUILD_STATUS_FILE: &str = "status.json";
pub const BUILD_LAUNCHED_FILE: &str = "launched";
pub const BUILD_IMAGE_FILE: &str = "image.tar";
pub const BUILD_EVIDENCE_FILE: &str = "evidence.json";
pub const BUILD_LOG_FILE: &str = "build.log";

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
const FIRST_REPO_ID: u64 = 1001;

/// Live `git cat-file --batch` processes, one per recently read repository.
const MAX_BLOB_READERS: usize = 4;
/// Saves hold files of at most 512 KiB; anything far larger is not an app file.
const MAX_BLOB_BYTES: usize = 32 * 1024 * 1024;
/// A failed build's `message` reaches `BuildRun` cut to this many characters.
pub const MAX_BUILD_MESSAGE_CHARS: usize = 500;

/// The only variables the build command inherits from the server. Everything else the API
/// holds (database URL, signing and internal secrets, keys) stays out of the build.
const BUILD_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "LANG",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "XDG_RUNTIME_DIR",
    "ADB_BASIS_UI_TGZ",
    // What `pipeline/recipe/build.sh` reads: the builder to use and the lab's mirrors.
    "ADB_BUILDX_BUILDER",
    "ADB_BUILDKIT_IMAGE",
    "ADB_NPM_REGISTRY",
    "ADB_UV_INDEX_URL",
    // A Docker client behind a proxy.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];
/// And every variable whose name starts with this.
const BUILD_ENV_PREFIX: &str = "ADB_BUILD_";

fn build_env_allowed(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|n| BUILD_ENV.contains(&n) || n.starts_with(BUILD_ENV_PREFIX))
}

/// Code points that reorder or hide text where a message is shown.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' | '\u{feff}'
    )
}

/// A failed build's message as `BuildRun` carries it: one line, no control or invisible
/// characters, at most [`MAX_BUILD_MESSAGE_CHARS`] characters. The text can come from the
/// app's own output, so it is never trusted as markup either.
fn clean_build_message(raw: &str) -> Option<String> {
    let spaced: String = raw
        .chars()
        .filter(|c| !is_invisible(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= MAX_BUILD_MESSAGE_CHARS {
        return Some(line);
    }
    let cut: String = line.chars().take(MAX_BUILD_MESSAGE_CHARS).collect();
    Some(format!("{cut}…"))
}

/// `builds/<release_id>/request.json`. The build command receives its path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalBuildRequest {
    #[serde(flatten)]
    pub dispatch: BuildDispatch,
    /// The bare repository to fetch `source_commit` from.
    pub repo_path: PathBuf,
    /// Where the build writes `status.json`, `image.tar` and `evidence.json`.
    pub build_dir: PathBuf,
    /// Assigned at dispatch so the build can put it in `evidence.json`.
    pub run_id: u64,
    pub run_attempt: u32,
}

/// `builds/<release_id>/status.json`, written by the build (temp file and rename).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalBuildStatus {
    pub state: BuildRunState,
    #[serde(default)]
    pub run_id: Option<u64>,
    #[serde(default)]
    pub run_attempt: Option<u32>,
    #[serde(default)]
    pub pipeline_commit: Option<String>,
    /// Why the build failed. `find_build` passes it on, cleaned and bounded, only when
    /// `state` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// True for a release ID that is safe as a directory name and a workflow input.
pub fn is_valid_release_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with(['.', '-'])
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(crate) fn require_release_id(id: &str) -> Result<(), SourceError> {
    if is_valid_release_id(id) {
        Ok(())
    } else {
        Err(SourceError::Invalid(format!(
            "`{}` is not an accepted release ID",
            truncate(id, 80)
        )))
    }
}

/// App IDs become file names and repository names.
pub(crate) fn require_app_id(id: &str) -> Result<(), SourceError> {
    if !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        Ok(())
    } else {
        Err(SourceError::Invalid(format!(
            "`{}` is not an accepted app ID",
            truncate(id, 80)
        )))
    }
}

/// Bare repositories and build requests under one directory. Clones share state.
#[derive(Clone)]
pub struct LocalHost {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for LocalHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalHost")
            .field("dir", &self.inner.dir)
            .field("build_command", &self.inner.build_command)
            .finish()
    }
}

struct Inner {
    dir: PathBuf,
    build_command: Option<PathBuf>,
    path_env: OsString,
    /// The allowed subset of the server's environment, the build command's whole
    /// environment.
    build_env: Vec<(OsString, OsString)>,
    /// Shared by every `LocalHost` this process opens on the same directory.
    lock: Arc<Mutex<()>>,
    trees: TreeCache,
    /// Most recently used first. Dropping one ends its process.
    blob_readers: Mutex<Vec<(u64, BlobReader)>>,
    /// Git processes started, for tests that bound them.
    started: AtomicU64,
}

/// A long-lived `git cat-file --batch` on one repository. Any error leaves it out of step
/// with its output, so the caller drops it.
struct BlobReader {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl BlobReader {
    /// The blob `id`, or `None` when the repository has no blob by that ID.
    fn read(&mut self, id: &str) -> std::io::Result<Option<Vec<u8>>> {
        let bad = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what);
        self.stdin.write_all(format!("{id}\n").as_bytes())?;
        self.stdin.flush()?;
        let mut header = Vec::new();
        (&mut self.stdout)
            .take(256)
            .read_until(b'\n', &mut header)?;
        if header.pop() != Some(b'\n') {
            return Err(bad("cat-file stopped answering"));
        }
        let header = String::from_utf8(header).map_err(|_| bad("unexpected cat-file output"))?;
        match header.split(' ').collect::<Vec<_>>().as_slice() {
            [oid, "missing"] if *oid == id => Ok(None),
            [oid, kind, size] if *oid == id => {
                let size: usize = size
                    .parse()
                    .map_err(|_| bad("unexpected cat-file output"))?;
                if size > MAX_BLOB_BYTES {
                    return Err(bad("object too large"));
                }
                let mut body = vec![0; size + 1];
                self.stdout.read_exact(&mut body)?;
                if body.pop() != Some(b'\n') {
                    return Err(bad("unexpected cat-file output"));
                }
                Ok((*kind == "blob").then_some(body))
            }
            _ => Err(bad("unexpected cat-file output")),
        }
    }
}

impl Drop for BlobReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn dir_lock(dir: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.entry(dir.to_path_buf()).or_default().clone()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn io_err(what: impl std::fmt::Display, err: std::io::Error) -> SourceError {
    SourceError::Unavailable(format!("{what}: {err}"))
}

/// Temp file in the same directory, then rename, so a reader never sees half a file.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SourceError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| io_err(format!("writing {}", path.display()), e))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), SourceError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| SourceError::Invalid(format!("serializing {}: {e}", path.display())))?;
    write_atomic(path, &bytes)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, SourceError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            SourceError::Unavailable(format!("{} is not readable: {e}", path.display()))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(format!("reading {}", path.display()), e)),
    }
}

struct GitOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl GitOutput {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }

    fn stdout_line(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_string()
    }

    fn failure(&self, what: &str) -> SourceError {
        SourceError::Unavailable(format!(
            "git {what} failed: {}",
            truncate(String::from_utf8_lossy(&self.stderr).trim(), 300)
        ))
    }
}

/// Removes a scratch index file however the commit attempt ends.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl LocalHost {
    /// Opens (creating if needed) a host directory. Fails if `git` cannot be run.
    ///
    /// The build command later gets only the allowed part of this process's environment
    /// as it is now: `PATH`, `HOME`, `TMPDIR`, `LANG`, `DOCKER_HOST`, `DOCKER_CONFIG`,
    /// `XDG_RUNTIME_DIR`, `ADB_BASIS_UI_TGZ` and every `ADB_BUILD_*` variable.
    pub fn open(
        dir: impl Into<PathBuf>,
        build_command: Option<PathBuf>,
    ) -> Result<Self, SourceError> {
        Self::open_with_env(dir, build_command, std::env::vars_os())
    }

    /// As [`LocalHost::open`], taking the build command's environment from `env`.
    fn open_with_env(
        dir: impl Into<PathBuf>,
        build_command: Option<PathBuf>,
        env: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, SourceError> {
        let dir = dir.into();
        for sub in ["repos", "builds", "home", "tmp"] {
            fs::create_dir_all(dir.join(sub))
                .map_err(|e| io_err(format!("creating {}", dir.join(sub).display()), e))?;
        }
        let dir = dir
            .canonicalize()
            .map_err(|e| io_err(format!("resolving {}", dir.display()), e))?;
        let host = Self {
            inner: Arc::new(Inner {
                lock: dir_lock(&dir),
                dir,
                build_command,
                path_env: std::env::var_os("PATH").unwrap_or_default(),
                build_env: env
                    .into_iter()
                    .filter(|(name, _)| build_env_allowed(name))
                    .collect(),
                trees: TreeCache::new(MAX_CACHED_TREE_ENTRIES),
                blob_readers: Mutex::new(Vec::new()),
                started: AtomicU64::new(0),
            }),
        };
        let version = host.inner.git(None, &["--version"], None, &[])?;
        if !version.ok() {
            return Err(version.failure("--version"));
        }
        Ok(host)
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// The bare repository of `repo_id` (which may not exist).
    pub fn repo_path(&self, repo_id: u64) -> PathBuf {
        self.inner.repo_git_dir(repo_id)
    }

    /// `builds/<release_id>`, where the build of that release writes its outputs.
    pub fn build_dir(&self, release_id: &str) -> Result<PathBuf, SourceError> {
        require_release_id(release_id)?;
        Ok(self.inner.build_dir(release_id))
    }

    #[cfg(test)]
    fn git_processes_started(&self) -> u64 {
        self.inner.started.load(Ordering::Relaxed)
    }

    /// Kills every `cat-file` process but keeps it in the pool, as if each had died.
    #[cfg(test)]
    fn kill_blob_readers(&self) {
        for (_, reader) in lock(&self.inner.blob_readers).iter_mut() {
            let _ = reader.child.kill();
            let _ = reader.child.wait();
        }
    }

    async fn run<R, F>(&self, f: F) -> Result<R, SourceError>
    where
        R: Send + 'static,
        F: FnOnce(&Inner) -> Result<R, SourceError> + Send + 'static,
    {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = inner.lock.lock().unwrap_or_else(|e| e.into_inner());
            f(&inner)
        })
        .await
        .map_err(|e| SourceError::Unavailable(format!("local source host task failed: {e}")))?
    }
}

impl Inner {
    fn repo_git_dir(&self, repo_id: u64) -> PathBuf {
        self.dir.join("repos").join(format!("{repo_id}.git"))
    }

    fn repo_meta_path(&self, repo_id: u64) -> PathBuf {
        self.dir.join("repos").join(format!("{repo_id}.json"))
    }

    fn build_dir(&self, release_id: &str) -> PathBuf {
        self.dir.join("builds").join(release_id)
    }

    /// `git` with a scrubbed environment, run in the host directory.
    fn git_command(&self, git_dir: Option<&Path>, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .env_clear()
            .env("PATH", &self.path_env)
            .env("HOME", self.dir.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("LC_ALL", "C")
            .current_dir(&self.dir);
        if let Some(git_dir) = git_dir {
            cmd.env("GIT_DIR", git_dir);
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd
    }

    fn spawn_git(&self, cmd: &mut Command) -> Result<Child, SourceError> {
        self.started.fetch_add(1, Ordering::Relaxed);
        cmd.spawn().map_err(|e| io_err("starting git", e))
    }

    fn git(
        &self,
        git_dir: Option<&Path>,
        args: &[&str],
        stdin: Option<Vec<u8>>,
        env: &[(&str, &str)],
    ) -> Result<GitOutput, SourceError> {
        let mut cmd = self.git_command(git_dir, args, env);
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = self.spawn_git(&mut cmd)?;
        // Write stdin from another thread so a large output cannot deadlock the pipe.
        let writer = match (stdin, child.stdin.take()) {
            (Some(bytes), Some(mut pipe)) => Some(std::thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            })),
            _ => None,
        };
        let output = child
            .wait_with_output()
            .map_err(|e| io_err("running git", e))?;
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        Ok(GitOutput {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    fn git_ok(
        &self,
        git_dir: &Path,
        args: &[&str],
        stdin: Option<Vec<u8>>,
        env: &[(&str, &str)],
    ) -> Result<Vec<u8>, SourceError> {
        let out = self.git(Some(git_dir), args, stdin, env)?;
        if out.ok() {
            Ok(out.stdout)
        } else {
            Err(out.failure(args.first().copied().unwrap_or("")))
        }
    }

    fn next_counter(&self, name: &str, first: u64) -> Result<u64, SourceError> {
        let path = self.dir.join(name);
        let next = match fs::read_to_string(&path) {
            Ok(text) => text.trim().parse::<u64>().map_err(|_| {
                SourceError::Unavailable(format!("{} is not a number", path.display()))
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => first,
            Err(e) => return Err(io_err(format!("reading {}", path.display()), e)),
        };
        write_atomic(&path, format!("{}\n", next + 1).as_bytes())?;
        Ok(next)
    }

    fn load_repo(&self, repo_id: u64) -> Result<Option<RepoRef>, SourceError> {
        read_json(&self.repo_meta_path(repo_id))
    }

    /// The bare repository of a provisioned repository, or `NotFound`.
    fn existing_repo(&self, repo_id: u64) -> Result<PathBuf, SourceError> {
        if self.repo_meta_path(repo_id).is_file() {
            Ok(self.repo_git_dir(repo_id))
        } else {
            Err(SourceError::NotFound(format!("repository {repo_id}")))
        }
    }

    fn all_repos(&self) -> Result<Vec<RepoRef>, SourceError> {
        let dir = self.dir.join("repos");
        let mut out = Vec::new();
        for entry in
            fs::read_dir(&dir).map_err(|e| io_err(format!("listing {}", dir.display()), e))?
        {
            let entry = entry.map_err(|e| io_err(format!("listing {}", dir.display()), e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name
                .strip_suffix(".json")
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            if let Some(repo) = self.load_repo(id)? {
                out.push(repo);
            }
        }
        out.sort_by_key(|r| r.id);
        Ok(out)
    }

    fn init_bare(&self, git_dir: &Path) -> Result<(), SourceError> {
        let path = git_dir.to_string_lossy().into_owned();
        let out = self.git(
            None,
            &[
                "-c",
                "init.defaultBranch=main",
                "init",
                "--bare",
                "--quiet",
                &path,
            ],
            None,
            &[],
        )?;
        if out.ok() {
            Ok(())
        } else {
            Err(out.failure("init"))
        }
    }

    fn provision(&self, req: &ProvisionRepo) -> Result<RepoRef, SourceError> {
        require_app_id(&req.app_id)?;
        for repo in self.all_repos()? {
            if repo.properties.get(stamps::REPO_APP_ID) == Some(&req.app_id) {
                // `git init` is safe to repeat and repairs a crash before the first write.
                self.init_bare(&self.repo_git_dir(repo.id))?;
                return Ok(repo);
            }
        }
        // ID first, then the repository, then the stamp: a crash in between leaves an
        // unstamped directory that nothing will ever adopt.
        let id = self.next_counter("next-id", FIRST_REPO_ID)?;
        self.init_bare(&self.repo_git_dir(id))?;
        let mut properties = BTreeMap::new();
        properties.insert(stamps::REPO_APP_ID.to_string(), req.app_id.clone());
        properties.insert(stamps::REPO_SLUG.to_string(), req.slug.clone());
        let repo = RepoRef {
            id,
            full_name: format!("local/app-{}", req.app_id),
            private: true,
            actions_enabled: false,
            properties,
        };
        write_json(&self.repo_meta_path(id), &repo)?;
        Ok(repo)
    }

    fn stamp(
        &self,
        repo_id: u64,
        properties: &BTreeMap<String, String>,
    ) -> Result<(), SourceError> {
        let mut repo = self
            .load_repo(repo_id)?
            .ok_or_else(|| SourceError::NotFound(format!("repository {repo_id}")))?;
        for (k, v) in properties {
            repo.properties.insert(k.clone(), v.clone());
        }
        write_json(&self.repo_meta_path(repo_id), &repo)
    }

    fn read_ref(&self, git_dir: &Path, branch: &str) -> Result<Option<String>, SourceError> {
        let full = format!("refs/heads/{branch}");
        let out = self.git(
            Some(git_dir),
            &["rev-parse", "--verify", "--quiet", &full],
            None,
            &[],
        )?;
        match out.code {
            Some(0) => Ok(Some(out.stdout_line())),
            Some(1) => Ok(None),
            _ => Err(out.failure("rev-parse")),
        }
    }

    fn commit_exists(&self, git_dir: &Path, id: &str) -> Result<bool, SourceError> {
        let spec = format!("{id}^{{commit}}");
        let out = self.git(Some(git_dir), &["cat-file", "-e", &spec], None, &[])?;
        Ok(out.ok())
    }

    fn require_commit(&self, git_dir: &Path, id: &str, what: &str) -> Result<(), SourceError> {
        require_object_id(id, what)?;
        if self.commit_exists(git_dir, id)? {
            Ok(())
        } else {
            Err(SourceError::NotFound(format!("{what} {id}")))
        }
    }

    fn write_tree(&self, git_dir: &Path, files: &[CommitFile]) -> Result<String, SourceError> {
        for f in files {
            if !is_valid_project_path(&f.path) {
                return Err(SourceError::Invalid(format!(
                    "`{}` is not a plain relative project path",
                    truncate(&f.path, 120)
                )));
            }
        }
        let ids: Vec<String> = files.iter().map(|f| git_blob_id(&f.content)).collect();
        // Refuses duplicates and file/directory clashes before anything is written.
        tree_id(
            files
                .iter()
                .zip(&ids)
                .map(|(f, id)| (f.path.as_str(), f.executable, id.as_str())),
        )?;

        // One `cat-file` call finds which blobs the repository lacks; only those are written.
        let mut query = Vec::new();
        for id in &ids {
            query.extend_from_slice(id.as_bytes());
            query.push(b'\n');
        }
        let present = self.git_ok(git_dir, &["cat-file", "--batch-check"], Some(query), &[])?;
        let mut missing: HashSet<String> = String::from_utf8_lossy(&present)
            .lines()
            .filter_map(|l| l.strip_suffix(" missing"))
            .map(str::to_string)
            .collect();
        for (file, id) in files.iter().zip(&ids) {
            if !missing.remove(id) {
                continue;
            }
            let out = self.git_ok(
                git_dir,
                &["hash-object", "-w", "--no-filters", "--stdin"],
                Some(file.content.clone()),
                &[],
            )?;
            let got = String::from_utf8_lossy(&out).trim().to_string();
            if &got != id {
                return Err(SourceError::Unavailable(format!(
                    "git stored `{}` as {got}, expected {id}",
                    truncate(&file.path, 120)
                )));
            }
        }

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let index = TempFile(self.dir.join("tmp").join(format!(
            "index-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )));
        let index_path = index.0.to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE", index_path.as_str())];
        let mut info = Vec::new();
        for (file, id) in files.iter().zip(&ids) {
            info.extend_from_slice(
                format!("{} {id}\t{}", file_mode(file.executable), file.path).as_bytes(),
            );
            info.push(0);
        }
        self.git_ok(
            git_dir,
            &["update-index", "--add", "-z", "--index-info"],
            Some(info),
            &env,
        )?;
        let tree = self.git_ok(git_dir, &["write-tree"], None, &env)?;
        Ok(String::from_utf8_lossy(&tree).trim().to_string())
    }

    fn create_commit(&self, repo_id: u64, spec: &CommitSpec) -> Result<String, SourceError> {
        let git_dir = self.existing_repo(repo_id)?;
        require_signature(&spec.author)?;
        if let Some(parent) = &spec.parent {
            self.require_commit(&git_dir, parent, "parent commit")?;
        }
        let tree = match &spec.tree {
            TreeSource::Files(files) => self.write_tree(&git_dir, files)?,
            TreeSource::CopyOf(commit) => {
                self.require_commit(&git_dir, commit, "commit")?;
                let spec = format!("{commit}^{{tree}}");
                let out = self.git_ok(&git_dir, &["rev-parse", "--verify", &spec], None, &[])?;
                String::from_utf8_lossy(&out).trim().to_string()
            }
        };
        let date = format!("@{} +0000", spec.timestamp.timestamp());
        let env = [
            ("GIT_AUTHOR_NAME", spec.author.name.as_str()),
            ("GIT_AUTHOR_EMAIL", spec.author.email.as_str()),
            ("GIT_AUTHOR_DATE", date.as_str()),
            ("GIT_COMMITTER_NAME", spec.author.name.as_str()),
            ("GIT_COMMITTER_EMAIL", spec.author.email.as_str()),
            ("GIT_COMMITTER_DATE", date.as_str()),
        ];
        let mut args = vec!["commit-tree", tree.as_str()];
        if let Some(parent) = &spec.parent {
            args.push("-p");
            args.push(parent);
        }
        // The message goes in on stdin, where `commit-tree` keeps it byte for byte.
        let out = self.git_ok(
            &git_dir,
            &args,
            Some(spec.message.as_bytes().to_vec()),
            &env,
        )?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    fn advance(
        &self,
        repo_id: u64,
        branch: &str,
        expected_old: Option<&str>,
        new: &str,
    ) -> Result<RefAdvance, SourceError> {
        let git_dir = self.existing_repo(repo_id)?;
        require_branch(branch)?;
        if let Some(old) = expected_old {
            require_object_id(old, "expected commit")?;
        }
        self.require_commit(&git_dir, new, "commit")?;
        let actual = self.read_ref(&git_dir, branch)?;
        if actual.as_deref() == Some(new) {
            return Ok(RefAdvance::AlreadyAt);
        }
        if actual.as_deref() != expected_old {
            return Ok(RefAdvance::Conflict { actual });
        }
        if let Some(old) = expected_old {
            // GitHub refuses a move that is not a fast-forward; refuse it here too so the
            // lab finds such a move before work does.
            let out = self.git(
                Some(&git_dir),
                &["merge-base", "--is-ancestor", old, new],
                None,
                &[],
            )?;
            match out.code {
                Some(0) => {}
                Some(1) => {
                    return Err(SourceError::Denied(format!(
                        "refs/heads/{branch}: {new} does not descend from {old}; branches only fast-forward"
                    )))
                }
                _ => return Err(out.failure("merge-base")),
            }
        }
        let full = format!("refs/heads/{branch}");
        let old = expected_old.unwrap_or(ZERO_OID);
        let out = self.git(Some(&git_dir), &["update-ref", &full, new, old], None, &[])?;
        if out.ok() {
            return Ok(RefAdvance::Advanced);
        }
        // Another process moved the branch between the read and the update.
        let actual = self.read_ref(&git_dir, branch)?;
        if actual.as_deref() == Some(new) {
            Ok(RefAdvance::AlreadyAt)
        } else if actual.as_deref() != expected_old {
            Ok(RefAdvance::Conflict { actual })
        } else {
            Err(out.failure("update-ref"))
        }
    }

    /// The regular files of `commit`, sorted by path: from the cache, or with one
    /// `cat-file -e` and one `ls-tree` that fill it.
    fn tree_of(&self, repo_id: u64, git_dir: &Path, commit: &str) -> Result<Tree, SourceError> {
        require_object_id(commit, "commit")?;
        if let Some(tree) = self.trees.get(repo_id, commit) {
            return Ok(tree);
        }
        self.require_commit(git_dir, commit, "commit")?;
        let out = self.git_ok(git_dir, &["ls-tree", "-r", "-l", "-z", commit], None, &[])?;
        let mut entries = Vec::new();
        for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let record = String::from_utf8_lossy(record);
            let Some((meta, path)) = record.split_once('\t') else {
                return Err(SourceError::Unavailable("unexpected ls-tree output".into()));
            };
            let fields: Vec<&str> = meta.split_whitespace().collect();
            if fields.len() != 4 || fields[1] != "blob" {
                continue;
            }
            let executable = match fields[0] {
                "100755" => true,
                "100644" => false,
                _ => continue,
            };
            if !is_object_id(fields[2]) {
                return Err(SourceError::Unavailable("unexpected ls-tree output".into()));
            }
            entries.push(TreeEntry {
                path: path.to_string(),
                executable,
                blob_id: fields[2].to_string(),
                size: fields[3].parse().unwrap_or(0),
            });
        }
        let tree = tree_cache::sorted(entries);
        self.trees.insert(repo_id, commit, tree.clone());
        Ok(tree)
    }

    fn read_tree(&self, repo_id: u64, commit: &str) -> Result<Vec<TreeEntry>, SourceError> {
        let git_dir = self.existing_repo(repo_id)?;
        Ok(self.tree_of(repo_id, &git_dir, commit)?.to_vec())
    }

    fn read_file(
        &self,
        repo_id: u64,
        commit: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, SourceError> {
        let git_dir = self.existing_repo(repo_id)?;
        if !is_valid_project_path(path) {
            return Err(SourceError::Invalid(format!(
                "`{}` is not a plain relative project path",
                truncate(path, 120)
            )));
        }
        let tree = self.tree_of(repo_id, &git_dir, commit)?;
        let Some(blob_id) = tree_cache::find(&tree, path).map(|e| e.blob_id.clone()) else {
            return Ok(None);
        };
        self.read_blob(repo_id, &git_dir, &blob_id)?
            .map(Some)
            .ok_or_else(|| {
                SourceError::Unavailable(format!(
                    "blob {blob_id} of `{}` is missing from repository {repo_id}",
                    truncate(path, 120)
                ))
            })
    }

    /// Reads one blob through the repository's `cat-file --batch` process, starting it
    /// when needed and once more if the running one fails.
    fn read_blob(
        &self,
        repo_id: u64,
        git_dir: &Path,
        id: &str,
    ) -> Result<Option<Vec<u8>>, SourceError> {
        let mut readers = lock(&self.blob_readers);
        let mut retried = false;
        loop {
            match readers.iter().position(|(r, _)| *r == repo_id) {
                Some(0) => {}
                Some(i) => {
                    let entry = readers.remove(i);
                    readers.insert(0, entry);
                }
                None => {
                    let reader = self.start_blob_reader(git_dir)?;
                    readers.insert(0, (repo_id, reader));
                    // Ends the least recently used process.
                    readers.truncate(MAX_BLOB_READERS);
                }
            }
            match readers[0].1.read(id) {
                Ok(found) => return Ok(found),
                Err(e) => {
                    readers.remove(0);
                    if retried {
                        return Err(io_err("reading a blob with git cat-file", e));
                    }
                    retried = true;
                }
            }
        }
    }

    fn start_blob_reader(&self, git_dir: &Path) -> Result<BlobReader, SourceError> {
        let mut cmd = self.git_command(Some(git_dir), &["cat-file", "--batch"], &[]);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = self.spawn_git(&mut cmd)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SourceError::Unavailable(
                "git cat-file started without pipes".into(),
            ));
        };
        Ok(BlobReader {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    fn list_commits(
        &self,
        repo_id: u64,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<CommitInfo>, SourceError> {
        let git_dir = self.existing_repo(repo_id)?;
        require_branch(branch)?;
        if limit == 0 || self.read_ref(&git_dir, branch)?.is_none() {
            return Ok(Vec::new());
        }
        let full = format!("refs/heads/{branch}");
        let max = format!("--max-count={limit}");
        let ids = self.git_ok(
            &git_dir,
            &["rev-list", "--first-parent", &max, &full],
            None,
            &[],
        )?;
        let ids: Vec<String> = String::from_utf8_lossy(&ids)
            .lines()
            .map(str::to_string)
            .collect();
        let mut query = Vec::new();
        for id in &ids {
            query.extend_from_slice(id.as_bytes());
            query.push(b'\n');
        }
        let out = self.git_ok(&git_dir, &["cat-file", "--batch"], Some(query), &[])?;
        let mut rest = out.as_slice();
        let mut commits = Vec::new();
        for id in ids {
            let newline = rest
                .iter()
                .position(|b| *b == b'\n')
                .ok_or_else(|| SourceError::Unavailable("short cat-file output".into()))?;
            let header = String::from_utf8_lossy(&rest[..newline]).into_owned();
            let size: usize = header
                .rsplit(' ')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| SourceError::Unavailable("unexpected cat-file output".into()))?;
            let body = rest
                .get(newline + 1..newline + 1 + size)
                .ok_or_else(|| SourceError::Unavailable("short cat-file output".into()))?;
            commits.push(parse_commit(&id, body)?);
            rest = rest.get(newline + 2 + size..).unwrap_or_default();
        }
        Ok(commits)
    }

    fn dispatch(&self, req: &BuildDispatch) -> Result<(), SourceError> {
        require_release_id(&req.release_id)?;
        // A build script will hand these to git; refuse anything that could be read as an option.
        require_app_id(&req.app_id)?;
        require_object_id(&req.source_commit, "source commit")?;
        let repo_path = self.existing_repo(req.repo_id)?;
        let build_dir = self.build_dir(&req.release_id);
        let request_path = build_dir.join(BUILD_REQUEST_FILE);
        if !request_path.is_file() {
            fs::create_dir_all(&build_dir)
                .map_err(|e| io_err(format!("creating {}", build_dir.display()), e))?;
            let request = LocalBuildRequest {
                dispatch: req.clone(),
                repo_path,
                build_dir: build_dir.clone(),
                run_id: self.next_counter("next-run-id", 1)?,
                run_attempt: 1,
            };
            write_json(&request_path, &request)?;
        }
        let Some(command) = &self.build_command else {
            return Ok(());
        };
        // The marker is written after the start, so a crash in between can start the
        // build twice but never leaves a request that nothing will ever build.
        let launched = build_dir.join(BUILD_LAUNCHED_FILE);
        if launched.exists() || build_dir.join(BUILD_STATUS_FILE).exists() {
            return Ok(());
        }
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(build_dir.join(BUILD_LOG_FILE))
            .map_err(|e| io_err("opening the build log", e))?;
        let log_err = log
            .try_clone()
            .map_err(|e| io_err("opening the build log", e))?;
        // The build runs the app's own code (in its sandboxed steps), so it gets none of
        // the server's secrets: only the allowed variables captured at open.
        let mut child = Command::new(command)
            .arg(&request_path)
            .env_clear()
            .envs(self.build_env.iter().map(|(k, v)| (k, v)))
            .current_dir(&build_dir)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log_err)
            .spawn()
            .map_err(|e| io_err(format!("starting build command {}", command.display()), e))?;
        // Reap the child when it exits; the caller never waits for a build.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        write_atomic(&launched, chrono::Utc::now().to_rfc3339().as_bytes())
    }

    fn find(&self, release_id: &str) -> Result<Option<BuildRun>, SourceError> {
        require_release_id(release_id)?;
        let build_dir = self.build_dir(release_id);
        let Some(request) = read_json::<LocalBuildRequest>(&build_dir.join(BUILD_REQUEST_FILE))?
        else {
            return Ok(None);
        };
        let status = read_json::<LocalBuildStatus>(&build_dir.join(BUILD_STATUS_FILE))?;
        let (state, run_id, run_attempt, pipeline_commit, message) = match status {
            Some(s) => (
                s.state,
                s.run_id.unwrap_or(request.run_id),
                s.run_attempt.unwrap_or(request.run_attempt),
                s.pipeline_commit.unwrap_or_default(),
                match s.state {
                    BuildRunState::Failed => s.message.as_deref().and_then(clean_build_message),
                    _ => None,
                },
            ),
            None => (
                BuildRunState::Queued,
                request.run_id,
                request.run_attempt,
                String::new(),
                None,
            ),
        };
        Ok(Some(BuildRun {
            release_id: release_id.to_string(),
            run_id,
            run_attempt,
            state,
            artifact_name: release_id.to_string(),
            pipeline_commit,
            url: format!("file://{}", build_dir.display()),
            message,
        }))
    }
}

/// Parses a raw commit object as `git cat-file` prints it.
fn parse_commit(id: &str, body: &[u8]) -> Result<CommitInfo, SourceError> {
    let text = String::from_utf8_lossy(body);
    let (headers, message) = text.split_once("\n\n").unwrap_or((&text, ""));
    let mut parent = None;
    let mut author = None;
    for line in headers.lines() {
        if let Some(p) = line.strip_prefix("parent ") {
            if parent.is_none() && is_object_id(p) {
                parent = Some(p.to_string());
            }
        } else if let Some(a) = line.strip_prefix("author ") {
            author = parse_ident(a);
        }
    }
    let (name, email, timestamp) = author
        .ok_or_else(|| SourceError::Unavailable(format!("commit {id} has no readable author")))?;
    Ok(CommitInfo {
        id: id.to_string(),
        parent,
        message: message.to_string(),
        author: Signature { name, email },
        timestamp: DateTime::from_timestamp(timestamp, 0)
            .ok_or_else(|| SourceError::Unavailable(format!("commit {id} has a bad date")))?,
    })
}

/// `Name <email> 1797768000 +0000`.
fn parse_ident(raw: &str) -> Option<(String, String, i64)> {
    let open = raw.find('<')?;
    let close = raw[open..].find('>')? + open;
    let name = raw[..open].trim_end().to_string();
    let email = raw[open + 1..close].to_string();
    let mut tail = raw[close + 1..].split_whitespace();
    let timestamp = tail.next()?.parse().ok()?;
    Some((name, email, timestamp))
}

#[async_trait]
impl SourceHost for LocalHost {
    fn kind(&self) -> &'static str {
        "local"
    }

    async fn provision_repo(&self, req: &ProvisionRepo) -> Result<RepoRef, SourceError> {
        let req = req.clone();
        self.run(move |h| h.provision(&req)).await
    }

    async fn get_repo(&self, repo_id: u64) -> Result<Option<RepoRef>, SourceError> {
        self.run(move |h| h.load_repo(repo_id)).await
    }

    async fn stamp_repo(
        &self,
        repo_id: u64,
        properties: &BTreeMap<String, String>,
    ) -> Result<(), SourceError> {
        let properties = properties.clone();
        self.run(move |h| h.stamp(repo_id, &properties)).await
    }

    async fn list_app_repos(&self) -> Result<Vec<RepoRef>, SourceError> {
        self.run(|h| {
            Ok(h.all_repos()?
                .into_iter()
                .filter(|r| r.properties.contains_key(stamps::REPO_APP_ID))
                .collect())
        })
        .await
    }

    async fn read_ref(&self, repo_id: u64, branch: &str) -> Result<Option<String>, SourceError> {
        let branch = branch.to_string();
        self.run(move |h| {
            require_branch(&branch)?;
            let git_dir = h.existing_repo(repo_id)?;
            h.read_ref(&git_dir, &branch)
        })
        .await
    }

    async fn create_commit(&self, repo_id: u64, spec: &CommitSpec) -> Result<String, SourceError> {
        let spec = spec.clone();
        self.run(move |h| h.create_commit(repo_id, &spec)).await
    }

    async fn advance_ref(
        &self,
        repo_id: u64,
        branch: &str,
        expected_old: Option<&str>,
        new: &str,
    ) -> Result<RefAdvance, SourceError> {
        let (branch, old, new) = (
            branch.to_string(),
            expected_old.map(str::to_string),
            new.to_string(),
        );
        self.run(move |h| h.advance(repo_id, &branch, old.as_deref(), &new))
            .await
    }

    async fn read_tree(&self, repo_id: u64, commit: &str) -> Result<Vec<TreeEntry>, SourceError> {
        let commit = commit.to_string();
        self.run(move |h| h.read_tree(repo_id, &commit)).await
    }

    async fn read_file(
        &self,
        repo_id: u64,
        commit: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, SourceError> {
        let (commit, path) = (commit.to_string(), path.to_string());
        self.run(move |h| h.read_file(repo_id, &commit, &path))
            .await
    }

    async fn list_commits(
        &self,
        repo_id: u64,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<CommitInfo>, SourceError> {
        let branch = branch.to_string();
        self.run(move |h| h.list_commits(repo_id, &branch, limit))
            .await
    }

    async fn dispatch_build(&self, req: &BuildDispatch) -> Result<(), SourceError> {
        let req = req.clone();
        self.run(move |h| h.dispatch(&req)).await
    }

    async fn find_build(&self, release_id: &str) -> Result<Option<BuildRun>, SourceError> {
        let release_id = release_id.to_string();
        self.run(move |h| h.find(&release_id)).await
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    use std::process::{Command, Stdio};

    pub(crate) fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::git_available;
    use super::*;
    use crate::objects::commit_id;
    use chrono::TimeZone;

    fn author() -> Signature {
        Signature {
            name: "Bob".into(),
            email: "bob@contoso.com".into(),
        }
    }

    fn files(list: &[(&str, bool, &str)]) -> TreeSource {
        TreeSource::Files(
            list.iter()
                .map(|(path, executable, body)| CommitFile {
                    path: (*path).into(),
                    executable: *executable,
                    content: body.as_bytes().to_vec(),
                })
                .collect(),
        )
    }

    fn spec(parent: Option<&str>, tree: TreeSource, message: &str) -> CommitSpec {
        CommitSpec {
            parent: parent.map(str::to_string),
            tree,
            author: author(),
            timestamp: chrono::Utc
                .with_ymd_and_hms(2026, 12, 20, 12, 0, 0)
                .unwrap(),
            message: message.into(),
        }
    }

    async fn provisioned(host: &LocalHost) -> RepoRef {
        host.provision_repo(&ProvisionRepo {
            app_id: "loc000000001".into(),
            slug: "local".into(),
            description: String::new(),
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn conforms() {
        if !git_available() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let host = LocalHost::open(dir.path(), None).unwrap();
        crate::conformance::run(&host).await;
    }

    #[tokio::test]
    async fn commit_ids_are_real_git_and_state_survives_reopening() {
        if !git_available() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let host = LocalHost::open(dir.path(), None).unwrap();
        let repo = provisioned(&host).await;
        let tree = files(&[
            ("src/a.txt", false, "hello"),
            ("run.sh", true, "#!/bin/sh\n"),
        ]);
        let first = host
            .create_commit(repo.id, &spec(None, tree.clone(), "save"))
            .await
            .unwrap();
        // The hasher GitHubHost relies on agrees with git byte for byte.
        let expected_tree = "8e11171991ccf464ccd1a74e671a8bd2c45ddd94";
        let ts = chrono::Utc
            .with_ymd_and_hms(2026, 12, 20, 12, 0, 0)
            .unwrap()
            .timestamp();
        assert_eq!(first, commit_id(expected_tree, None, &author(), ts, "save"));
        assert_eq!(
            host.advance_ref(repo.id, "draft", None, &first)
                .await
                .unwrap(),
            RefAdvance::Advanced
        );
        let second = host
            .create_commit(
                repo.id,
                &spec(
                    Some(&first),
                    files(&[("run.sh", true, "#!/bin/sh\n")]),
                    "two\n\nbody\n",
                ),
            )
            .await
            .unwrap();

        // A second host on the same directory (a restarted server) sees everything.
        let reopened = LocalHost::open(dir.path(), None).unwrap();
        assert_eq!(provisioned(&reopened).await.id, repo.id);
        assert_eq!(
            reopened.read_ref(repo.id, "draft").await.unwrap(),
            Some(first.clone())
        );
        assert_eq!(
            reopened
                .create_commit(
                    repo.id,
                    &spec(
                        Some(&first),
                        files(&[("run.sh", true, "#!/bin/sh\n")]),
                        "two\n\nbody\n"
                    )
                )
                .await
                .unwrap(),
            second
        );
        assert_eq!(
            reopened
                .advance_ref(repo.id, "draft", Some(&first), &second)
                .await
                .unwrap(),
            RefAdvance::Advanced
        );
        assert_eq!(
            host.advance_ref(repo.id, "draft", Some(&first), &second)
                .await
                .unwrap(),
            RefAdvance::AlreadyAt
        );
        let log = host.list_commits(repo.id, "draft", 10).await.unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].message, "two\n\nbody\n");
        assert_eq!(log[0].parent.as_deref(), Some(first.as_str()));
        assert_eq!(log[1].message, "save");
        assert_eq!(log[1].timestamp.timestamp(), ts);

        // A move that is not a fast-forward is refused even when the old value matches.
        let unrelated = host
            .create_commit(
                repo.id,
                &spec(None, files(&[("x", false, "x")]), "unrelated"),
            )
            .await
            .unwrap();
        assert!(matches!(
            host.advance_ref(repo.id, "draft", Some(&second), &unrelated)
                .await,
            Err(SourceError::Denied(_))
        ));
        assert_eq!(host.read_ref(repo.id, "draft").await.unwrap(), Some(second));

        // A repository directory without its stamp file is never adopted.
        assert_eq!(host.get_repo(repo.id + 1).await.unwrap(), None);
        assert!(matches!(
            host.read_ref(repo.id + 1, "draft").await,
            Err(SourceError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn bad_input_is_refused_before_git_runs() {
        if !git_available() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let host = LocalHost::open(dir.path(), None).unwrap();
        let repo = provisioned(&host).await;
        for tree in [
            files(&[("../x", false, "x")]),
            files(&[("a", false, "x"), ("a/b", false, "y")]),
            files(&[("a", false, "x"), ("a", false, "x")]),
        ] {
            assert!(matches!(
                host.create_commit(repo.id, &spec(None, tree, "bad")).await,
                Err(SourceError::Invalid(_))
            ));
        }
        let mut sneaky = spec(None, files(&[("a", false, "x")]), "m");
        sneaky.author.name = "Eve <eve@example.com>\nx".into();
        assert!(matches!(
            host.create_commit(repo.id, &sneaky).await,
            Err(SourceError::Invalid(_))
        ));
        assert!(matches!(
            host.read_ref(repo.id, "--upload-pack=x").await,
            Err(SourceError::Invalid(_))
        ));
        assert!(matches!(
            host.find_build("../etc").await,
            Err(SourceError::Invalid(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn builds_are_requested_once_and_followed_through_status_json() {
        use std::os::unix::fs::PermissionsExt;
        if !git_available() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("build.sh");
        fs::write(
            &script,
            "#!/bin/sh\nd=$(dirname \"$1\")\necho run >> \"$d/calls\"\n\
             printf '{\"state\":\"succeeded\",\"run_id\":77,\"run_attempt\":1,\"pipeline_commit\":\"abc\"}' > \"$d/status.tmp\"\n\
             mv \"$d/status.tmp\" \"$d/status.json\"\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        // Let any fork that inherited the script's write handle reach exec first.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let host = LocalHost::open(dir.path().join("host"), Some(script)).unwrap();
        let repo = provisioned(&host).await;
        let dispatch = BuildDispatch {
            release_id: "rel-1".into(),
            app_id: "loc000000001".into(),
            repo_id: repo.id,
            source_commit: "a".repeat(40),
            template_version: "1".into(),
        };
        assert_eq!(host.find_build("rel-1").await.unwrap(), None);
        host.dispatch_build(&dispatch).await.unwrap();
        host.dispatch_build(&dispatch).await.unwrap();

        let build_dir = host.build_dir("rel-1").unwrap();
        let mut run = None;
        for _ in 0..100 {
            let found = host.find_build("rel-1").await.unwrap().unwrap();
            if found.state == BuildRunState::Succeeded {
                run = Some(found);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let run = run.expect("the build command never wrote status.json");
        assert_eq!(run.run_id, 77);
        assert_eq!(run.pipeline_commit, "abc");
        assert_eq!(run.artifact_name, "rel-1");
        host.dispatch_build(&dispatch).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let calls = fs::read_to_string(build_dir.join("calls")).unwrap();
        assert_eq!(calls.lines().count(), 1);

        let request: LocalBuildRequest =
            serde_json::from_slice(&fs::read(build_dir.join(BUILD_REQUEST_FILE)).unwrap()).unwrap();
        assert_eq!(request.dispatch, dispatch);
        assert_eq!(request.repo_path, host.repo_path(repo.id));
    }

    #[tokio::test]
    async fn find_build_follows_status_json_without_a_command() {
        if !git_available() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let host = LocalHost::open(dir.path(), None).unwrap();
        let repo = provisioned(&host).await;
        let dispatch = BuildDispatch {
            release_id: "rel-2".into(),
            app_id: "loc000000001".into(),
            repo_id: repo.id,
            source_commit: "b".repeat(40),
            template_version: "1".into(),
        };
        host.dispatch_build(&dispatch).await.unwrap();
        let first: LocalBuildRequest = serde_json::from_slice(
            &fs::read(host.build_dir("rel-2").unwrap().join(BUILD_REQUEST_FILE)).unwrap(),
        )
        .unwrap();
        host.dispatch_build(&dispatch).await.unwrap();
        let queued = host.find_build("rel-2").await.unwrap().unwrap();
        assert_eq!(queued.state, BuildRunState::Queued);
        assert_eq!(queued.run_id, first.run_id);

        let status_path = host.build_dir("rel-2").unwrap().join(BUILD_STATUS_FILE);
        for (raw, state) in [
            ("running", BuildRunState::Running),
            ("failed", BuildRunState::Failed),
            ("succeeded", BuildRunState::Succeeded),
        ] {
            fs::write(
                &status_path,
                format!("{{\"state\":\"{raw}\",\"run_attempt\":2}}"),
            )
            .unwrap();
            let run = host.find_build("rel-2").await.unwrap().unwrap();
            assert_eq!(run.state, state);
            assert_eq!(run.run_attempt, 2);
            assert_eq!(run.run_id, first.run_id);
        }
        fs::write(&status_path, "{\"state\":").unwrap();
        assert!(matches!(
            host.find_build("rel-2").await,
            Err(SourceError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn a_failed_build_reports_a_bounded_clean_message() {
        if !git_available() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let host = LocalHost::open(dir.path(), None).unwrap();
        let repo = provisioned(&host).await;
        host.dispatch_build(&BuildDispatch {
            release_id: "rel-3".into(),
            app_id: "loc000000001".into(),
            repo_id: repo.id,
            source_commit: "c".repeat(40),
            template_version: "1".into(),
        })
        .await
        .unwrap();
        let status_path = host.build_dir("rel-3").unwrap().join(BUILD_STATUS_FILE);
        let write = |state: &str, message: Option<String>| {
            let mut status = serde_json::json!({ "state": state, "run_id": 5 });
            if let Some(m) = message {
                status["message"] = serde_json::json!(m);
            }
            fs::write(&status_path, status.to_string()).unwrap();
        };

        // The app's own output can reach the message: control and bidi characters go,
        // whitespace collapses to single spaces, and the length is bounded.
        let noisy = format!(
            "smoke:\u{1b}[31m not ready\r\n\tafter 30 s \u{202e}gnp.exe\u{0}{}",
            "x".repeat(5_000)
        );
        write("failed", Some(noisy));
        let message = host
            .find_build("rel-3")
            .await
            .unwrap()
            .unwrap()
            .message
            .unwrap();
        assert!(
            message.starts_with("smoke: [31m not ready after 30 s gnp.exe xxx"),
            "{message}"
        );
        assert!(!message.chars().any(|c| c.is_control() || c == '\u{202e}'));
        assert_eq!(message.chars().count(), MAX_BUILD_MESSAGE_CHARS + 1);
        assert!(message.ends_with('…'));

        write("failed", Some("typecheck: target typecheck failed".into()));
        assert_eq!(
            host.find_build("rel-3")
                .await
                .unwrap()
                .unwrap()
                .message
                .as_deref(),
            Some("typecheck: target typecheck failed")
        );
        // Only a failed build carries a message, and an empty one is none.
        for (state, message) in [
            ("succeeded", Some("all good".to_string())),
            ("running", Some("working".to_string())),
            ("failed", Some(" \n\u{7}\u{200b} ".to_string())),
            ("failed", None),
        ] {
            write(state, message);
            assert_eq!(
                host.find_build("rel-3").await.unwrap().unwrap().message,
                None,
                "{state}"
            );
        }
    }

    #[tokio::test]
    async fn reading_a_commit_starts_a_bounded_number_of_git_processes() {
        if !git_available() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let host = LocalHost::open(dir.path(), None).unwrap();
        let repo = provisioned(&host).await;
        let paths: Vec<String> = (0..24)
            .map(|i| format!("src/part{}/file{i}.txt", i % 4))
            .collect();
        let list: Vec<(&str, bool, &str)> = paths
            .iter()
            .map(|p| (p.as_str(), false, p.as_str()))
            .collect();
        let commit = host
            .create_commit(repo.id, &spec(None, files(&list), "many"))
            .await
            .unwrap();

        // A reopened host (a restarted server) has nothing cached.
        let cold = LocalHost::open(dir.path(), None).unwrap();
        let before = cold.git_processes_started();
        let tree = cold.read_tree(repo.id, &commit).await.unwrap();
        assert_eq!(tree.len(), paths.len());
        for e in &tree {
            let body = cold.read_file(repo.id, &commit, &e.path).await.unwrap();
            assert_eq!(body.as_deref(), Some(e.path.as_bytes()));
        }
        // `cat-file -e`, `ls-tree` and one `cat-file --batch`, whatever the file count.
        let started = cold.git_processes_started() - before;
        assert!(
            started <= 3,
            "{started} git processes for {} files",
            tree.len()
        );

        // Warm: no process at all, and a path the commit lacks costs nothing either.
        let before = cold.git_processes_started();
        for e in &tree {
            cold.read_file(repo.id, &commit, &e.path).await.unwrap();
        }
        assert_eq!(
            cold.read_file(repo.id, &commit, "src/absent.txt")
                .await
                .unwrap(),
            None
        );
        assert_eq!(cold.git_processes_started() - before, 0);

        // A reader that died is replaced on the next read.
        cold.kill_blob_readers();
        let first = &tree[0];
        assert_eq!(
            cold.read_file(repo.id, &commit, &first.path)
                .await
                .unwrap()
                .as_deref(),
            Some(first.path.as_bytes())
        );
        assert_eq!(cold.git_processes_started() - before, 1);
    }

    #[test]
    fn only_listed_and_adb_build_variables_reach_the_build() {
        for name in [
            "PATH",
            "HOME",
            "TMPDIR",
            "LANG",
            "DOCKER_HOST",
            "DOCKER_CONFIG",
            "XDG_RUNTIME_DIR",
            "ADB_BASIS_UI_TGZ",
            "ADB_BUILD_MEMORY",
            "ADB_BUILD_CPUS",
            "ADB_BUILDX_BUILDER",
            "ADB_NPM_REGISTRY",
            "HTTPS_PROXY",
        ] {
            assert!(build_env_allowed(OsStr::new(name)), "{name}");
        }
        for name in [
            "ADB_DATABASE_URL",
            "DATABASE_URL",
            "ADB_JWT_SECRET",
            "ADB_INTERNAL_SECRET",
            "ADB_GITHUB_PROVISIONING_KEY_PATH",
            "ADB_GATEWAY_SECRET_FILE",
            "ADB_BUILD",
            "adb_build_memory",
            "LC_ALL",
            "SSH_AUTH_SOCK",
            "path",
        ] {
            assert!(!build_env_allowed(OsStr::new(name)), "{name}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_build_command_gets_only_the_allowed_environment() {
        use std::os::unix::fs::PermissionsExt;
        if !git_available() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("build.sh");
        fs::write(
            &script,
            "#!/bin/sh\nd=$(dirname \"$1\")\nenv > \"$d/env.tmp\"\nmv \"$d/env.tmp\" \"$d/env.txt\"\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        // Let any fork that inherited the script's write handle reach exec first.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut env: Vec<(OsString, OsString)> = vec![("PATH".into(), path)];
        for (name, value) in [
            ("HOME", "/home/builder"),
            ("LANG", "C.UTF-8"),
            ("ADB_BASIS_UI_TGZ", "/srv/basis-ui.tgz"),
            ("ADB_BUILD_MEMORY", "2g"),
            // What the API holds; none of it may reach the build.
            ("ADB_DATABASE_URL", "sentinel-database"),
            ("DATABASE_URL", "sentinel-database"),
            ("ADB_JWT_SECRET", "sentinel-jwt"),
            ("ADB_INTERNAL_SECRET", "sentinel-internal"),
            ("ADB_GITHUB_PROVISIONING_KEY_PATH", "sentinel-key-path"),
        ] {
            env.push((name.into(), value.into()));
        }
        let host = LocalHost::open_with_env(dir.path().join("host"), Some(script), env).unwrap();
        let repo = provisioned(&host).await;
        host.dispatch_build(&BuildDispatch {
            release_id: "rel-env".into(),
            app_id: "loc000000001".into(),
            repo_id: repo.id,
            source_commit: "d".repeat(40),
            template_version: "1".into(),
        })
        .await
        .unwrap();
        let env_file = host.build_dir("rel-env").unwrap().join("env.txt");
        let mut seen = None;
        for _ in 0..100 {
            if let Ok(text) = fs::read_to_string(&env_file) {
                seen = Some(text);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let seen = seen.expect("the build command never wrote its environment");
        assert!(!seen.contains("sentinel"), "{seen}");
        let names: Vec<&str> = seen
            .lines()
            .filter_map(|l| l.split_once('=').map(|(n, _)| n))
            .collect();
        for name in &names {
            // The shell adds its own working-directory and level variables.
            assert!(
                build_env_allowed(OsStr::new(name))
                    || matches!(*name, "PWD" | "OLDPWD" | "SHLVL" | "_"),
                "{name} reached the build"
            );
        }
        for expected in [
            "HOME=/home/builder",
            "LANG=C.UTF-8",
            "ADB_BASIS_UI_TGZ=/srv/basis-ui.tgz",
            "ADB_BUILD_MEMORY=2g",
        ] {
            assert!(seen.lines().any(|l| l == expected), "{expected} missing");
        }
    }
}
