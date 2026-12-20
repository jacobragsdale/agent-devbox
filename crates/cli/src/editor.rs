//! Editor discovery for doctor and isolated Remote-SSH launches.
use crate::args::EditorChoice;
use crate::config::parse_host_alias;
use crate::error::{CliError, CliResult};
use agent_devbox_protocol::ErrorCode;
#[cfg(test)]
use std::fs;
use std::io;
use std::path::PathBuf;

// Windows editor distributions normally put code.cmd and cursor.cmd on PATH.
// Command's implicit extension search only considers .exe. Keep PATH order and
// never resolve a launcher from the repository via a relative PATH entry.
#[cfg(any(windows, test))]
fn windows_editor_path(bin: &str, dirs: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    dirs.filter(|dir| dir.is_absolute()).find_map(|dir| {
        ["exe", "cmd"]
            .into_iter()
            .map(|extension| dir.join(bin).with_extension(extension))
            .find(|path| path.is_file())
    })
}

pub(crate) fn tool_path(bin: &str) -> io::Result<PathBuf> {
    #[cfg(windows)]
    if matches!(bin, "code" | "cursor") {
        return std::env::var_os("PATH")
            .and_then(|paths| windows_editor_path(bin, std::env::split_paths(&paths)))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "editor not on PATH"));
    }
    Ok(PathBuf::from(bin))
}

#[test]
fn windows_editor_launchers_follow_path_order() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("Editor bin");
    fs::create_dir(&first).unwrap();
    fs::write(first.join("code.cmd"), b"").unwrap();
    fs::write(root.path().join("code.exe"), b"").unwrap();
    let dirs = || [first.clone(), root.path().to_owned()].into_iter();
    assert_eq!(
        windows_editor_path("code", dirs()),
        Some(first.join("code.cmd"))
    );
    fs::write(first.join("code.exe"), b"").unwrap();
    assert_eq!(
        windows_editor_path("code", dirs()),
        Some(first.join("code.exe"))
    );
    assert_eq!(windows_editor_path("cursor", dirs()), None);
}

#[test]
fn editor_launch_rejects_untrusted_arguments() {
    assert!(launch_editor(EditorChoice::Code, "adb-test1234&other").is_err());
}

/// Launches Cursor or VS Code against Remote-SSH `adb-<id>` at `/work/repo`.
pub fn launch_editor(editor: EditorChoice, host_alias: &str) -> CliResult<()> {
    let bin = match editor {
        EditorChoice::Cursor => "cursor",
        EditorChoice::Code => "code",
        EditorChoice::Ssh | EditorChoice::None => return Ok(()),
    };
    parse_host_alias(host_alias)?;
    spawn_editor(bin, host_alias).map_err(|e| {
        CliError::with_hint(
            ErrorCode::SetupRequired,
            format!("failed to launch `{bin}`: {e}"),
            format!("Ensure `{bin}` is on PATH or re-run with --editor ssh / --no-launch."),
        )
    })?;
    Ok(())
}

#[cfg(not(windows))]
fn spawn_editor(bin: &str, host_alias: &str) -> io::Result<()> {
    std::process::Command::new(bin)
        .args([
            "--remote",
            &format!("ssh-remote+{host_alias}"),
            "/work/repo",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(any(windows, test))]
fn windows_editor_command(path: &str, host_alias: &str) -> io::Result<String> {
    if path.contains(['"', '%', '\r', '\n', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid editor path",
        ));
    }
    // The alias has already passed parse_host_alias. Never put a slug or a repo
    // URL on this command line. Disable AutoRun and delayed expansion for cmd.
    let args = format!("--remote ssh-remote+{host_alias} /work/repo");
    Ok(if path.ends_with(".cmd") {
        format!(r#"cmd.exe /d /v:off /s /c ""{path}" {args}""#)
    } else {
        format!(r#""{path}" {args}"#)
    })
}

#[cfg(windows)]
fn spawn_editor(bin: &str, host_alias: &str) -> io::Result<()> {
    let launcher = tool_path(bin)?
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "non-Unicode editor path"))?;
    let line = windows_editor_command(&launcher, host_alias)?;
    let exe = if launcher.ends_with(".cmd") {
        format!(
            r"{}\cmd.exe",
            winsafe::GetSystemDirectory().map_err(io::Error::other)?
        )
    } else {
        launcher
    };
    // Even with Stdio::null(), std::process::Command passes inheritable
    // PowerShell pipe handles to the editor. JSON readers then wait for it to exit.
    let _child = winsafe::CreateProcess(
        Some(&exe),
        Some(&line),
        None,
        None,
        false,
        winsafe::co::CREATE::NO_WINDOW,
        &[],
        None,
        &mut winsafe::STARTUPINFO::default(),
    )
    .map_err(io::Error::other)?;
    Ok(())
}

#[test]
fn windows_launcher_quotes_spaces_and_rejects_expansion() {
    let alias = "adb-01234567";
    let line = windows_editor_command(r"C:\Editor bin\code.cmd", alias).unwrap();
    assert_eq!(
        line,
        r#"cmd.exe /d /v:off /s /c ""C:\Editor bin\code.cmd" --remote ssh-remote+adb-01234567 /work/repo""#
    );
    let line = windows_editor_command(r"C:\Editor bin\cursor.exe", alias).unwrap();
    assert_eq!(
        line,
        r#""C:\Editor bin\cursor.exe" --remote ssh-remote+adb-01234567 /work/repo"#
    );
    for invalid in [
        r"C:\%NAME%\code.cmd",
        "C:\\dir\nother\\code.cmd",
        "dir\"\\code.cmd",
    ] {
        assert!(windows_editor_command(invalid, alias).is_err());
    }
}
