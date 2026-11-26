//! Shell command execution tool.

use super::{
    Tool, ToolContext, ToolOutput, optional_bool, optional_str, optional_u64, required_str,
    schema_object,
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::process::Command;
use tracing::debug;

pub struct RunShell;

#[async_trait]
impl Tool for RunShell {
    fn name(&self) -> &'static str {
        "run_shell"
    }

    fn description(&self) -> &'static str {
        "Run a non-interactive shell command in the workspace and return stdout, stderr and the exit code. \
         Use it for builds, tests, git, and file inspection. Commands have no TTY; avoid interactive programs. \
         A timeout kills the whole process group."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "command": {
                    "type": "string",
                    "description": "Shell command line, executed with the configured shell (default /bin/sh -c)."
                },
                "cwd": {
                    "type": "string",
                    "description": "Working directory, relative to the workspace. Defaults to the workspace root."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600,
                    "description": "Timeout in seconds. Defaults to tools.shell_timeout_secs (120)."
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "Start the command in the background and return a process id. Use process_output/process_stop."
                },
                "env": {
                    "type": "object",
                    "additionalProperties": {"type": "string"},
                    "description": "Extra environment variables for this command (KEY=string)."
                },
                "stdin": {
                    "type": "string",
                    "description": "Text to feed to the command's standard input, then closed."
                },
                "description": {
                    "type": "string",
                    "description": "Short human-readable description of what this command does (used in process listings)."
                }
            }),
            &["command"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let command = required_str(&args, "command")?.trim().to_string();
        if command.is_empty() {
            bail!("command must not be empty");
        }

        let explicit_cwd = optional_str(&args, "cwd")
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|path| ctx.resolve(path))
            .transpose()?;
        let (script, cwd) = {
            let mut state = ctx.shell_state.lock().unwrap();
            if let Some(cwd) = &explicit_cwd {
                state.set_cwd(cwd.clone());
            }
            let cwd = explicit_cwd.clone().unwrap_or_else(|| state.cwd.clone());
            let (script, _) = state.prepare(&ctx.shell, &command);
            (script, cwd)
        };
        if !cwd.is_dir() {
            bail!("working directory {} does not exist", ctx.display(&cwd));
        }

        let timeout_secs = optional_u64(&args, "timeout_secs")?
            .unwrap_or(ctx.shell_timeout.as_secs())
            .clamp(1, 600);
        let background = optional_bool(&args, "run_in_background", false)?;
        let env_vars = parse_env(&args)?;
        let stdin_input = optional_str(&args, "stdin")
            .filter(|input| !input.is_empty())
            .map(str::to_string);
        let description = optional_str(&args, "description")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        let sandboxed = super::sandbox::wrap(&ctx.sandbox, &ctx.shell, &script, &cwd)?;
        let mut command_builder = if let Some(plan) = sandboxed {
            let mut command = Command::new(plan.program);
            command.args(plan.args);
            command
        } else {
            let mut command = Command::new(&ctx.shell);
            command.args(super::shell_state::shell_args(&ctx.shell, &script));
            command
        };
        command_builder
            .current_dir(&cwd)
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .env("GIT_TERMINAL_PROMPT", "0");
        for (key, value) in &env_vars {
            command_builder.env(key, value);
        }
        // Secret hygiene: never log raw env values.
        if !env_vars.is_empty() {
            debug!(
                tool = "run_shell",
                env_keys = env_vars
                    .iter()
                    .map(|(key, _)| key.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }

        if background {
            let id = ctx.processes.spawn(
                command_builder,
                command.clone(),
                ctx.display(&cwd),
                description.clone(),
                ctx.max_output_bytes,
            )?;
            return Ok(ToolOutput::text(format!(
                "started background process {id}\ncwd: {}{}\nuse process_output with id={id}, or process_stop to kill it",
                ctx.display(&cwd),
                description
                    .map(|text| format!("\ndescription: {text}"))
                    .unwrap_or_default(),
            )));
        }

        let observer: Option<super::process::OutputObserver> =
            ctx.progress.as_ref().map(|reporter| {
                let reporter = reporter.clone();
                std::sync::Arc::new(move |stream, bytes: &[u8]| {
                    reporter.report(stream, &String::from_utf8_lossy(bytes));
                }) as super::process::OutputObserver
            });
        let output = super::process::run_with_stdin_observed(
            command_builder,
            Duration::from_secs(timeout_secs),
            ctx.max_output_bytes,
            stdin_input.as_deref().map(str::as_bytes),
            observer,
        )
        .await
        .with_context(|| format!("cannot run command: {command}"))?;

        let (stdout, new_cwd) = {
            let mut state = ctx.shell_state.lock().unwrap();
            let (stdout, new_cwd) = state.consume_cwd(&output.stdout);
            if let Some(new_cwd) = new_cwd {
                let canonical = new_cwd.canonicalize().unwrap_or(new_cwd);
                let allowed = ctx
                    .sandbox_root
                    .as_ref()
                    .map(|root| canonical.starts_with(root))
                    .unwrap_or(true);
                if allowed && canonical.is_dir() {
                    state.set_cwd(canonical);
                }
            }
            (stdout, state.cwd.clone())
        };

        let status_line = if output.timed_out {
            format!("timed out after {timeout_secs}s (process group killed)")
        } else if let Some(code) = output.exit_code() {
            format!("exit code: {code}")
        } else {
            "terminated by signal".to_string()
        };

        let stdout = if stdout.is_empty() {
            "(empty)".to_string()
        } else {
            stdout.trim_end_matches('\n').to_string()
        };
        let stderr = if output.stderr.is_empty() {
            "(empty)".to_string()
        } else {
            output.stderr.trim_end_matches('\n').to_string()
        };

        let mut rendered = format!(
            "status: {status_line}\ncwd: {}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
            ctx.display(&new_cwd)
        );
        if let Some(description) = &description {
            rendered = format!("{description}\n{rendered}");
        }
        if output.stdout_truncated {
            rendered.push_str("\n(stdout truncated)");
        }
        if output.stderr_truncated {
            rendered.push_str("\n(stderr truncated)");
        }

        let mut result = ToolOutput::text(rendered);
        // Sentinel codes: normal exit, or negative (-1 timeout, -2 signal).
        result.metadata.exit_code = Some(if output.timed_out {
            -1
        } else {
            output.exit_code().map(i64::from).unwrap_or(-2)
        });
        if output.stdout_truncated || output.stderr_truncated {
            result.metadata.truncated = Some(true);
        }
        Ok(result)
    }
}

/// Extra env vars from the `env` argument: {"KEY": "value"}.
fn parse_env(args: &Value) -> Result<Vec<(String, String)>> {
    let Some(object) = args.get("env") else {
        return Ok(Vec::new());
    };
    let Some(map) = object.as_object() else {
        bail!("argument 'env' must be an object of string values");
    };
    let mut vars: Vec<(String, String)> = Vec::new();
    for (key, value) in map {
        let value = value
            .as_str()
            .with_context(|| format!("env['{key}'] must be a string"))?;
        vars.push((key.clone(), value.to_string()));
    }
    Ok(vars)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use serde_json::json;
    use tempfile::tempdir;

    fn context(root: &std::path::Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    #[tokio::test]
    async fn runs_commands_in_workspace() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let output = RunShell
            .execute(json!({"command": "pwd && printf hi"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("exit code: 0"));
        assert!(output.content.contains("hi"));
        assert!(output.content.contains("--- stdout ---"));
    }

    #[tokio::test]
    async fn reports_nonzero_exit() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let output = RunShell
            .execute(json!({"command": "echo bad >&2; exit 7"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("exit code: 7"));
        assert!(output.content.contains("bad"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn runs_inside_bubblewrap_when_available() {
        if !std::process::Command::new("bwrap")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let dir = tempdir().unwrap();
        let mut ctx = context(dir.path());
        ctx.sandbox.enabled = true;
        ctx.sandbox.backend = "bwrap".to_string();
        ctx.sandbox.allow_network = false;
        let output = RunShell
            .execute(json!({"command": "printf sandboxed"}), &ctx)
            .await;
        match output {
            Ok(output) => assert!(output.content.contains("sandboxed")),
            // Some CI containers disable user namespaces; the wrapper itself is
            // still covered by the unit test.
            Err(err) => assert!(
                err.to_string().contains("bwrap") || err.to_string().contains("sandbox"),
                "unexpected sandbox error: {err:#}"
            ),
        }
    }

    #[tokio::test]
    async fn persists_cwd_between_commands() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let ctx = context(dir.path());
        RunShell
            .execute(json!({"command": "cd sub"}), &ctx)
            .await
            .unwrap();
        let output = RunShell
            .execute(json!({"command": "pwd"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("/sub"));
    }

    #[tokio::test]
    async fn starts_and_stops_background_processes() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let output = RunShell
            .execute(
                json!({"command": "printf bg; sleep 10", "run_in_background": true}),
                &ctx,
            )
            .await
            .unwrap();
        let id = output
            .content
            .split("started background process ")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        let process = super::super::background::ProcessOutputTool
            .execute(json!({"id": id, "wait_secs": 1}), &ctx)
            .await
            .unwrap();
        assert!(process.content.contains("bg"));
        super::super::background::ProcessStopTool
            .execute(json!({"id": id}), &ctx)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn refuses_path_outside_sandbox() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let err = RunShell
            .execute(json!({"command": "pwd", "cwd": ".."}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside the sandbox"));
    }

    #[tokio::test]
    async fn passes_env_stdin_and_description() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let output = RunShell
            .execute(
                json!({
                    "command": "printf \"$HELLO\"; cat",
                    "env": {"HELLO": "envok"},
                    "stdin": "input-body",
                    "description": "echo test"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("envok"), "got: {}", output.content);
        assert!(
            output.content.contains("input-body"),
            "got: {}",
            output.content
        );
        assert!(
            output.content.starts_with("echo test"),
            "got: {}",
            output.content
        );
        assert_eq!(output.metadata.exit_code, Some(0));
    }

    #[tokio::test]
    async fn metadata_reports_exit_code_and_timeout_sentinel() {
        let dir = tempdir().unwrap();
        let mut ctx = context(dir.path());
        ctx.shell_timeout = Duration::from_secs(1);
        let output = RunShell
            .execute(json!({"command": "exit 5"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output.metadata.exit_code, Some(5));

        let slow = RunShell
            .execute(json!({"command": "sleep 10", "timeout_secs": 1}), &ctx)
            .await
            .unwrap();
        assert_eq!(slow.metadata.exit_code, Some(-1));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::config::ToolsConfig;
    use serde_json::json;
    use tempfile::tempdir;

    #[tokio::test]
    async fn runs_powershell_commands_and_reports_exit_codes() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let output = RunShell
            .execute(json!({"command": "Write-Output 'hi'; exit 3"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("hi"), "{}", output.content);
        assert!(
            output.content.contains("exit code: 3"),
            "{}",
            output.content
        );
    }
}
