//! Child processes started for `Run`, checks, the preview and the screenshot browser.
//!
//! Every command runs in its own process group so a timeout or a cancel reaches the
//! background children it started. Signals are sent with bash's builtin `kill`, which
//! needs neither `unsafe` nor procps in the image.

use std::ffi::OsString;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

pub const RUN_TAIL_BYTES: usize = 16 * 1024;
pub const DEFAULT_RUN_TIMEOUT_SECS: u32 = 120;
pub const MAX_RUN_TIMEOUT_SECS: u32 = 900;
const TERM_GRACE: Duration = Duration::from_secs(2);
/// After the command exits, how long a background child may keep its output pipes open
/// before the reader stops waiting for them.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// True for variables that carry or locate the workspace token. They never reach a command.
pub fn is_token_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    (upper.starts_with("AGENT_DEVBOX_") || upper.starts_with("ADB_")) && upper.contains("TOKEN")
}

/// The environment for project commands: `vars` without the workspace token variables.
pub fn child_env_from<I>(vars: I) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    vars.into_iter()
        .filter(|(name, _)| !is_token_env(&name.to_string_lossy()))
        .collect()
}

/// `bash -lc <command>` in `cwd` with exactly `env`.
pub fn shell_command(command: &str, cwd: &Path, env: &[(OsString, OsString)]) -> Command {
    let mut cmd = Command::new("bash");
    cmd.arg("-lc")
        .arg(command)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)));
    cmd
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    Exited(i32),
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct RunOutput {
    pub end: RunEnd,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub duration: Duration,
}

#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    pub timeout: Duration,
    pub tail_bytes: usize,
    /// Kill whatever is left of the process group after a normal exit (browser helpers).
    pub reap_group: bool,
}

impl RunOptions {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            tail_bytes: RUN_TAIL_BYTES,
            reap_group: false,
        }
    }
}

struct Tail {
    buf: Vec<u8>,
    cap: usize,
    total: u64,
}

impl Tail {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            total: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.total += data.len() as u64;
        self.buf.extend_from_slice(data);
        if self.buf.len() > self.cap.saturating_mul(2) {
            let cut = self.buf.len() - self.cap;
            self.buf.drain(..cut);
        }
    }

    fn finish(&self) -> (String, bool) {
        let (text, cut) = crate::util::utf8_tail(&self.buf, self.cap);
        (text, cut || self.total > self.buf.len() as u64)
    }
}

async fn pump<R: AsyncRead + Unpin>(mut reader: R, tail: Arc<Mutex<Tail>>) {
    let mut chunk = vec![0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => tail
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(&chunk[..n]),
        }
    }
}

async fn cancelled(rx: Option<watch::Receiver<bool>>) {
    if let Some(mut rx) = rx {
        if rx.wait_for(|c| *c).await.is_ok() {
            return;
        }
    }
    std::future::pending::<()>().await
}

pub fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// Runs `cmd` with stdin closed and bounded tails of stdout and stderr, in its own process
/// group. A timeout or a cancel terminates the whole group.
pub async fn run_bounded(
    mut cmd: Command,
    opts: RunOptions,
    cancel: Option<watch::Receiver<bool>>,
) -> std::io::Result<RunOutput> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let start = Instant::now();
    let mut child = tokio::process::Command::from(cmd).spawn()?;
    let pgid = child.id();
    let out = Arc::new(Mutex::new(Tail::new(opts.tail_bytes)));
    let err = Arc::new(Mutex::new(Tail::new(opts.tail_bytes)));
    let readers = [
        child
            .stdout
            .take()
            .map(|s| tokio::spawn(pump(s, Arc::clone(&out)))),
        child
            .stderr
            .take()
            .map(|s| tokio::spawn(pump(s, Arc::clone(&err)))),
    ];

    let end = tokio::select! {
        status = child.wait() => RunEnd::Exited(exit_code(status?)),
        _ = tokio::time::sleep(opts.timeout) => RunEnd::TimedOut,
        _ = cancelled(cancel) => RunEnd::Cancelled,
    };
    if let Some(pgid) = pgid {
        if !matches!(end, RunEnd::Exited(_)) || opts.reap_group {
            terminate_group(pgid, &mut child).await;
        }
    }
    for reader in readers.into_iter().flatten() {
        let abort = reader.abort_handle();
        if tokio::time::timeout(PIPE_GRACE, reader).await.is_err() {
            abort.abort();
        }
    }
    let (stdout, out_cut) = out.lock().unwrap_or_else(|e| e.into_inner()).finish();
    let (stderr, err_cut) = err.lock().unwrap_or_else(|e| e.into_inner()).finish();
    Ok(RunOutput {
        end,
        stdout,
        stderr,
        truncated: out_cut || err_cut,
        duration: start.elapsed(),
    })
}

/// TERM to the group, a short grace for the leader, then KILL to whatever remains.
pub async fn terminate_group(pgid: u32, child: &mut tokio::process::Child) {
    signal_group(pgid, "TERM").await;
    let _ = tokio::time::timeout(TERM_GRACE, child.wait()).await;
    signal_group(pgid, "KILL").await;
    let _ = tokio::time::timeout(TERM_GRACE, child.wait()).await;
}

fn group_signal_command(pgid: u32, signal: &str) -> Option<Command> {
    // `kill -- -1` would signal every process the user owns; never signal our own group.
    if pgid <= 1 || own_pgid() == Some(pgid) {
        return None;
    }
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(r#"kill -s "$0" -- "-$1""#)
        .arg(signal)
        .arg(pgid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Some(cmd)
}

/// Sends `signal` (`TERM`, `KILL`) to process group `pgid`. Errors (group gone) are ignored.
pub async fn signal_group(pgid: u32, signal: &str) {
    if let Some(cmd) = group_signal_command(pgid, signal) {
        let _ = tokio::process::Command::from(cmd).status().await;
    }
}

/// Blocking form of [`signal_group`] for synchronous callers and drop guards.
pub fn signal_group_blocking(pgid: u32, signal: &str) {
    if let Some(mut cmd) = group_signal_command(pgid, signal) {
        let _ = cmd.status();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcStat {
    pub state: char,
    pub pgrp: u32,
    /// Clock ticks after boot; with the PID it identifies one process across PID reuse.
    pub starttime: u64,
}

pub fn proc_stat(pid: u32) -> Option<ProcStat> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses; fields resume after the last `)`.
    let rest = &raw[raw.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(ProcStat {
        state: fields.first()?.chars().next()?,
        pgrp: fields.get(2)?.parse().ok()?,
        starttime: fields.get(19)?.parse().ok()?,
    })
}

/// True while `pid` exists and is not a zombie.
pub fn is_running(pid: u32) -> bool {
    proc_stat(pid).is_some_and(|s| !matches!(s.state, 'Z' | 'X' | 'x'))
}

fn own_pgid() -> Option<u32> {
    proc_stat(std::process::id()).map(|s| s.pgrp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env() -> Vec<(OsString, OsString)> {
        vec![
            ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
            ("HOME".into(), std::env::temp_dir().into_os_string()),
        ]
    }

    #[test]
    fn token_variables_are_recognised() {
        for name in [
            "AGENT_DEVBOX_POD_TOKEN_FILE",
            "AGENT_DEVBOX_WORKSPACE_TOKEN",
            "adb_token",
        ] {
            assert!(is_token_env(name), "{name}");
        }
        for name in ["PATH", "HOME", "GITHUB_TOKEN_X", "AGENT_DEVBOX_POD_API_URL"] {
            assert!(!is_token_env(name), "{name}");
        }
        let env = child_env_from(vec![
            ("PATH".into(), "/bin".into()),
            ("AGENT_DEVBOX_POD_TOKEN".into(), "secret".into()),
        ]);
        assert_eq!(env.len(), 1);
    }

    #[tokio::test]
    async fn tails_keep_the_end_of_long_output() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = shell_command(
            "for i in $(seq 1 5000); do echo line-$i; done; echo err >&2; exit 4",
            tmp.path(),
            &test_env(),
        );
        let mut opts = RunOptions::new(Duration::from_secs(30));
        opts.tail_bytes = 1024;
        let out = run_bounded(cmd, opts, None).await.unwrap();
        assert_eq!(out.end, RunEnd::Exited(4));
        assert!(out.truncated);
        assert!(out.stdout.len() <= 1024);
        assert!(out.stdout.ends_with("line-5000\n"));
        assert_eq!(out.stderr, "err\n");
    }
}
