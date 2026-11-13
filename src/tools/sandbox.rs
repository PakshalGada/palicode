//! Optional OS sandboxing for shell commands.
//!
//! Linux uses bubblewrap; macOS uses `sandbox-exec`. The workspace is writable,
//! the rest of the filesystem is read-only, and network access is denied unless
//! `sandbox.allow_network` is true.

use crate::config::SandboxConfig;
use anyhow::{Result, bail};
use std::path::Path;
use std::process::Command;

pub struct SandboxCommand {
    pub program: String,
    pub args: Vec<String>,
}

pub fn wrap(
    config: &SandboxConfig,
    shell: &str,
    script: &str,
    cwd: &Path,
) -> Result<Option<SandboxCommand>> {
    if !config.enabled {
        return Ok(None);
    }
    let backend = config.backend.trim().to_ascii_lowercase();
    let backend = match backend.as_str() {
        "" | "auto" => {
            if cfg!(target_os = "linux") && which("bwrap") {
                "bwrap".to_string()
            } else if cfg!(target_os = "macos") && which("sandbox-exec") {
                "sandbox-exec".to_string()
            } else if cfg!(windows) {
                // Job Objects are applied at process creation, not wrapped.
                return Ok(None);
            } else {
                return Ok(None);
            }
        }
        "none" | "off" => return Ok(None),
        "windows-job" | "job" => {
            if cfg!(windows) {
                return Ok(None);
            }
            bail!("sandbox backend 'windows-job' is only available on Windows");
        }
        other => other.to_string(),
    };
    match backend.as_str() {
        "bwrap" | "bubblewrap" => {
            if !which("bwrap") {
                bail!("sandbox backend 'bwrap' is not installed");
            }
            let cwd = cwd.to_string_lossy().to_string();
            let mut args = vec![
                "--die-with-parent".to_string(),
                "--unshare-pid".to_string(),
                "--unshare-ipc".to_string(),
                "--unshare-uts".to_string(),
                "--ro-bind".to_string(),
                "/".to_string(),
                "/".to_string(),
                "--tmpfs".to_string(),
                "/tmp".to_string(),
                "--dev".to_string(),
                "/dev".to_string(),
                "--proc".to_string(),
                "/proc".to_string(),
                "--bind".to_string(),
                cwd.clone(),
                cwd.clone(),
                "--chdir".to_string(),
                cwd,
            ];
            if !config.allow_network {
                args.push("--unshare-net".to_string());
            }
            args.push(shell.to_string());
            args.push("-c".to_string());
            args.push(script.to_string());
            Ok(Some(SandboxCommand {
                program: "bwrap".to_string(),
                args,
            }))
        }
        "sandbox-exec" | "macos" => {
            if !which("sandbox-exec") {
                bail!("sandbox backend 'sandbox-exec' is not available");
            }
            let cwd = cwd.to_string_lossy().replace('"', "\\\"");
            let network = if config.allow_network {
                ""
            } else {
                "(deny network*)"
            };
            let profile = format!(
                "(version 1)\n(allow default)\n{network}\n\
                 (deny file-write*)\n\
                 (allow file-write* (subpath \"{cwd}\") (subpath \"/tmp\") (subpath \"/private/tmp\"))\n"
            );
            Ok(Some(SandboxCommand {
                program: "sandbox-exec".to_string(),
                args: vec![
                    "-p".to_string(),
                    profile,
                    shell.to_string(),
                    "-c".to_string(),
                    script.to_string(),
                ],
            }))
        }
        other => {
            bail!(
                "unknown sandbox backend '{other}' (use auto, bwrap, sandbox-exec, windows-job, or none)"
            )
        }
    }
}

pub fn backend_available(config: &SandboxConfig) -> bool {
    if !config.enabled {
        return false;
    }
    match config.backend.trim().to_ascii_lowercase().as_str() {
        "auto" | "" => {
            (cfg!(target_os = "linux") && which("bwrap"))
                || (cfg!(target_os = "macos") && which("sandbox-exec"))
                || cfg!(windows)
        }
        "bwrap" | "bubblewrap" => which("bwrap"),
        "sandbox-exec" | "macos" => which("sandbox-exec"),
        "windows-job" | "job" => cfg!(windows),
        _ => false,
    }
}

fn which(program: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!(
            "command -v {} >/dev/null 2>&1",
            program.replace('\'', "'\\''")
        ))
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn disabled_sandbox_is_a_noop() {
        let config = SandboxConfig::default();
        assert!(
            wrap(&config, "/bin/sh", "true", Path::new("/tmp"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn unknown_backend_is_rejected() {
        let config = SandboxConfig {
            enabled: true,
            backend: "nope".to_string(),
            ..SandboxConfig::default()
        };
        assert!(wrap(&config, "/bin/sh", "true", Path::new("/tmp")).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bwrap_plan_isolates_network_when_requested() {
        if !which("bwrap") {
            return;
        }
        let config = SandboxConfig {
            enabled: true,
            backend: "bwrap".to_string(),
            allow_network: false,
            ..SandboxConfig::default()
        };
        let plan = wrap(&config, "/bin/sh", "echo hi", Path::new("/tmp"))
            .unwrap()
            .unwrap();
        assert_eq!(plan.program, "bwrap");
        assert!(plan.args.iter().any(|arg| arg == "--unshare-net"));
        assert!(plan.args.iter().any(|arg| arg == "--bind"));
    }
}
