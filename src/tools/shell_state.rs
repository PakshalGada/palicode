//! Per-session shell state: a one-time alias/function/PATH snapshot and a
//! persistent working directory.
//!
//! The snapshot is produced by the configured shell's login/interactive startup
//! files, then sourced before each command. Commands are wrapped with a
//! trailing PWD marker so `cd` survives between tool calls.

use anyhow::{Context, Result};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CWD_MARKER: &str = "__PALICODE_CWD__";

#[derive(Debug)]
pub struct ShellState {
    pub cwd: PathBuf,
    snapshot_enabled: bool,
    persistent_cwd: bool,
    snapshot: Option<PathBuf>,
    attempted: bool,
}

impl ShellState {
    pub fn new(cwd: PathBuf, snapshot_enabled: bool, persistent_cwd: bool) -> Self {
        Self {
            cwd,
            snapshot_enabled,
            persistent_cwd,
            snapshot: None,
            attempted: false,
        }
    }

    /// Build the shell-specific script. Returns the script and cwd.
    pub fn prepare(&mut self, shell: &str, command: &str) -> (String, PathBuf) {
        match shell_kind(shell) {
            ShellKind::PowerShell => {
                return (
                    powershell_script(command, self.persistent_cwd),
                    self.cwd.clone(),
                );
            }
            ShellKind::Cmd => {
                return (cmd_script(command), self.cwd.clone());
            }
            ShellKind::Posix => {}
        }
        self.ensure_snapshot(shell);
        let mut script = String::new();
        if let Some(snapshot) = &self.snapshot {
            script.push_str(&format!(
                "if [ -f {quoted} ]; then . {quoted}; fi\n",
                quoted = shell_quote(&snapshot.to_string_lossy())
            ));
            script.push_str("shopt -s expand_aliases 2>/dev/null || true\n");
        }
        script.push_str(command);
        script.push('\n');
        script.push_str("__palicode_status=$?\n");
        if self.persistent_cwd {
            script.push_str(&format!("printf '\\n{CWD_MARKER}%s\\n' \"$PWD\"\n"));
        }
        script.push_str("exit $__palicode_status\n");
        (script, self.cwd.clone())
    }

    /// Extract the cwd marker from captured stdout, returning cleaned output.
    pub fn consume_cwd(&mut self, stdout: &str) -> (String, Option<PathBuf>) {
        let Some(index) = stdout.rfind(CWD_MARKER) else {
            return (stdout.to_string(), None);
        };
        let before = &stdout[..index];
        let after = &stdout[index + CWD_MARKER.len()..];
        let new_cwd = after
            .lines()
            .next()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let cleaned = before.trim_end_matches('\n').to_string();
        (cleaned, new_cwd)
    }

    pub fn set_cwd(&mut self, cwd: PathBuf) {
        self.cwd = cwd;
    }

    fn ensure_snapshot(&mut self, shell: &str) {
        if self.attempted || !self.snapshot_enabled {
            return;
        }
        self.attempted = true;
        let base = Path::new(shell)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(shell);
        // `declare -f` is bash-specific; zsh/fish cannot reuse this snapshot.
        if base != "bash" && !base.starts_with("bash") {
            return;
        }
        let Some(dir) = snapshot_dir() else {
            return;
        };
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        shell.hash(&mut hasher);
        std::env::var("HOME").ok().hash(&mut hasher);
        let path = dir.join(format!("snapshot-{:x}.sh", hasher.finish()));

        if path.is_file() {
            self.snapshot = Some(path);
            return;
        }

        let output = std::process::Command::new(shell)
            .arg("-lc")
            .arg("alias -p 2>/dev/null; declare -f 2>/dev/null; export -p 2>/dev/null")
            .stdin(std::process::Stdio::null())
            .output();
        let Ok(output) = output else {
            return;
        };
        if output.status.success() {
            let _ = std::fs::write(&path, &output.stdout);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            self.snapshot = Some(path);
        }
    }
}

/// Shell-specific script arguments (supports PowerShell/cmd on Windows).
pub fn shell_args(shell: &str, script: &str) -> Vec<String> {
    let base = Path::new(shell)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();
    match base.as_str() {
        "powershell" | "pwsh" => vec!["-NoProfile".into(), "-Command".into(), script.into()],
        "cmd" => vec!["/C".into(), script.into()],
        _ => vec!["-c".into(), script.into()],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellKind {
    Posix,
    PowerShell,
    Cmd,
}

fn shell_kind(shell: &str) -> ShellKind {
    let base = Path::new(shell)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();
    match base.as_str() {
        "powershell" | "pwsh" => ShellKind::PowerShell,
        "cmd" => ShellKind::Cmd,
        _ => ShellKind::Posix,
    }
}

fn powershell_script(command: &str, persistent_cwd: bool) -> String {
    let mut script = String::new();
    script.push_str(command);
    script.push('\n');
    script.push_str(
        "$__palicode_status = if ($null -ne $LASTEXITCODE) { $LASTEXITCODE } elseif ($?) { 0 } else { 1 }\n",
    );
    if persistent_cwd {
        script.push_str("Write-Output ''\n");
        script.push_str("Write-Output \"");
        script.push_str(CWD_MARKER);
        script.push_str("$($PWD.Path)\"\n");
    }
    script.push_str("exit $__palicode_status\n");
    script
}

fn cmd_script(command: &str) -> String {
    // cmd does not preserve cwd between invocations; keep the exit code.
    format!("{command}\r\nexit /b %ERRORLEVEL%\r\n")
}

fn snapshot_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_SHELL_SNAPSHOT_DIR") {
        return Some(PathBuf::from(path));
    }
    let base = dirs::data_local_dir()?;
    Some(base.join(crate::config::APP_NAME).join("shell-snapshots"))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Run a hook/status-line command with a timeout, returning stdout and status.
pub async fn run_capture(
    shell: &str,
    command: &str,
    cwd: &Path,
    timeout: Duration,
) -> Result<(String, String, Option<i32>)> {
    run_capture_with_input(shell, command, cwd, timeout, None).await
}

/// Run a short command, optionally feeding `input` to its stdin. Used by the
/// status-line command, which receives the JSON payload on stdin.
pub async fn run_capture_with_input(
    shell: &str,
    command: &str,
    cwd: &Path,
    timeout: Duration,
    input: Option<&str>,
) -> Result<(String, String, Option<i32>)> {
    let mut child = tokio::process::Command::new(shell)
        .args(shell_args(shell, command))
        .current_dir(cwd)
        .stdin(if input.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("cannot run command: {command}"))?;
    if let Some(input) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.write_all(b"\n").await;
        let _ = stdin.shutdown().await;
    }
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(result) => {
            let output = result.context("cannot collect command output")?;
            Ok((
                String::from_utf8_lossy(&output.stdout).to_string(),
                String::from_utf8_lossy(&output.stderr).to_string(),
                output.status.code(),
            ))
        }
        Err(_) => {
            // `kill_on_drop(true)` kills the child when the future is dropped.
            anyhow::bail!("command timed out after {}s", timeout.as_secs())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cwd_marker() {
        let mut state = ShellState::new(PathBuf::from("/tmp"), false, true);
        let (out, cwd) = state.consume_cwd("hello\n__PALICODE_CWD__/tmp/sub\n");
        assert_eq!(out, "hello");
        assert_eq!(cwd, Some(PathBuf::from("/tmp/sub")));
    }

    #[test]
    fn wraps_commands_with_pwd_marker() {
        let mut state = ShellState::new(PathBuf::from("/tmp"), false, true);
        let (script, cwd) = state.prepare("/bin/sh", "pwd");
        assert_eq!(cwd, PathBuf::from("/tmp"));
        assert!(script.contains("__PALICODE_CWD__"));
        assert!(script.contains("pwd"));
    }

    #[test]
    fn powershell_uses_last_exit_code_and_cwd_marker() {
        let mut state = ShellState::new(PathBuf::from(r"C:\work"), false, true);
        let (script, _) = state.prepare("powershell.exe", "Get-Location");
        assert!(script.contains("$LASTEXITCODE"));
        assert!(script.contains("__PALICODE_CWD__"));
        assert!(script.contains("$($PWD.Path)"));
        assert!(script.contains("exit $__palicode_status"));
        assert_eq!(
            shell_args("pwsh", "echo hi"),
            vec!["-NoProfile", "-Command", "echo hi"]
        );
    }

    #[test]
    fn cmd_uses_slash_c() {
        assert_eq!(shell_args("cmd.exe", "dir"), vec!["/C", "dir"]);
        let mut state = ShellState::new(PathBuf::from(r"C:\work"), false, false);
        let (script, _) = state.prepare("cmd.exe", "dir");
        assert!(script.contains("exit /b %ERRORLEVEL%"));
    }
}
