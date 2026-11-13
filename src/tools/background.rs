//! Background process registry used by `run_shell(run_in_background=true)`.
//!
//! Each process gets a short id, captured stdout/stderr (bounded), and a status
//! that can be polled with `process_output` or killed with `process_stop`.

use super::{Tool, ToolContext, ToolOutput, optional_u64, required_str, schema_object};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessStatus {
    Running,
    Exited(i32),
    Signaled,
    Failed(String),
}

impl ProcessStatus {
    pub fn label(&self) -> String {
        match self {
            ProcessStatus::Running => "running".to_string(),
            ProcessStatus::Exited(code) => format!("exited ({code})"),
            ProcessStatus::Signaled => "signaled".to_string(),
            ProcessStatus::Failed(error) => format!("failed: {error}"),
        }
    }

    pub fn running(&self) -> bool {
        matches!(self, ProcessStatus::Running)
    }
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub id: String,
    pub command: String,
    pub description: Option<String>,
    pub cwd: String,
    pub pid: Option<u32>,
    pub started: Instant,
    pub status: ProcessStatus,
}

#[derive(Debug, Clone)]
pub struct ProcessSnapshot {
    pub info: ProcessInfo,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Default)]
struct Captured {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    total_out: usize,
    total_err: usize,
}

struct BackgroundProcess {
    info: Mutex<ProcessInfo>,
    captured: Arc<Mutex<Captured>>,
    #[cfg(windows)]
    job: Option<crate::tools::winjob::Job>,
}

/// Shared registry. Cloning is cheap and shares the same processes.
#[derive(Clone, Default)]
pub struct ProcessRegistry {
    processes: Arc<Mutex<HashMap<String, Arc<BackgroundProcess>>>>,
    notified: Arc<Mutex<HashSet<String>>>,
    sequence: Arc<AtomicU64>,
}

impl ProcessRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn(
        &self,
        mut command: Command,
        command_label: String,
        cwd: String,
        description: Option<String>,
        max_bytes: usize,
    ) -> Result<String> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command
            .spawn()
            .with_context(|| "cannot spawn background command")?;
        let pid = child.id();
        #[cfg(windows)]
        let job = crate::tools::process::assign_job(&child);
        let stdout = child
            .stdout
            .take()
            .context("cannot capture background stdout")?;
        let stderr = child
            .stderr
            .take()
            .context("cannot capture background stderr")?;

        let id = format!("proc_{}", self.sequence.fetch_add(1, Ordering::Relaxed) + 1);
        let captured = Arc::new(Mutex::new(Captured::default()));
        let max = max_bytes.max(256);
        tokio::spawn(drain(stdout, captured.clone(), max, true));
        tokio::spawn(drain(stderr, captured.clone(), max, false));

        let process = Arc::new(BackgroundProcess {
            info: Mutex::new(ProcessInfo {
                id: id.clone(),
                command: command_label,
                description,
                cwd,
                pid,
                started: Instant::now(),
                status: ProcessStatus::Running,
            }),
            captured,
            #[cfg(windows)]
            job,
        });
        self.processes
            .lock()
            .unwrap()
            .insert(id.clone(), Arc::clone(&process));
        self.monitor(child, process);
        Ok(id)
    }

    fn monitor(&self, mut child: Child, process: Arc<BackgroundProcess>) {
        tokio::spawn(async move {
            let status = match child.wait().await {
                Ok(status) => match status.code() {
                    Some(code) => ProcessStatus::Exited(code),
                    None => ProcessStatus::Signaled,
                },
                Err(err) => ProcessStatus::Failed(err.to_string()),
            };
            if let Ok(mut info) = process.info.lock() {
                info.status = status;
            }
        });
    }

    pub async fn snapshot(&self, id: &str, wait: Duration) -> Option<ProcessSnapshot> {
        let process = self.processes.lock().ok()?.get(id).cloned()?;
        let deadline = Instant::now() + wait;
        loop {
            let info = process.info.lock().ok()?.clone();
            if !info.status.running() || Instant::now() >= deadline {
                return Some(snapshot(process, info));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn stop(&self, id: &str) -> Result<ProcessInfo> {
        let process = self
            .processes
            .lock()
            .ok()
            .and_then(|processes| processes.get(id).cloned())
            .with_context(|| format!("unknown background process '{id}'"))?;
        let info = process.info.lock().unwrap().clone();
        if !info.status.running() {
            return Ok(info);
        }
        if let Some(pid) = info.pid {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            #[cfg(windows)]
            if let Some(job) = &process.job {
                job.terminate();
            }
            #[cfg(not(unix))]
            {
                let _ = pid;
            }
        }
        // The monitor updates the status after wait() returns.
        Ok(ProcessInfo {
            status: ProcessStatus::Signaled,
            ..info
        })
    }

    pub fn list(&self) -> Vec<ProcessInfo> {
        let Ok(processes) = self.processes.lock() else {
            return Vec::new();
        };
        let mut list: Vec<ProcessInfo> = processes
            .values()
            .filter_map(|process| process.info.lock().ok().map(|info| info.clone()))
            .collect();
        list.sort_by_key(|left| std::cmp::Reverse(left.started));
        list
    }

    /// Completed processes not yet reported to the agent.
    pub fn take_completions(&self) -> Vec<String> {
        let Ok(processes) = self.processes.lock() else {
            return Vec::new();
        };
        let mut notified = match self.notified.lock() {
            Ok(notified) => notified,
            Err(_) => return Vec::new(),
        };
        let mut completions = Vec::new();
        for (id, process) in processes.iter() {
            let Ok(info) = process.info.lock() else {
                continue;
            };
            if !info.status.running() && notified.insert(id.clone()) {
                completions.push(format!(
                    "background process {} ({}) `{}` {}",
                    id,
                    info.description.as_deref().unwrap_or(""),
                    info.command,
                    info.status.label()
                ));
            }
        }
        completions
    }

    pub fn summary(&self) -> String {
        let list = self.list();
        if list.is_empty() {
            return "No background processes.".to_string();
        }
        let mut lines = Vec::new();
        for info in list {
            lines.push(format!(
                "{}  {:<18}  {:<40}  {}  {}",
                info.id,
                info.status.label(),
                truncate(&info.command, 40),
                info.cwd,
                format_duration(info.started.elapsed())
            ));
        }
        lines.join("\n")
    }
}

fn snapshot(process: Arc<BackgroundProcess>, info: ProcessInfo) -> ProcessSnapshot {
    let captured = process.captured.lock().unwrap();
    ProcessSnapshot {
        info,
        stdout: String::from_utf8_lossy(&captured.stdout).to_string(),
        stderr: String::from_utf8_lossy(&captured.stderr).to_string(),
        stdout_truncated: captured.total_out > captured.stdout.len(),
        stderr_truncated: captured.total_err > captured.stderr.len(),
    }
}

async fn drain<R: AsyncRead + Unpin>(
    mut reader: R,
    captured: Arc<Mutex<Captured>>,
    limit: usize,
    stdout: bool,
) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                let mut captured = captured.lock().unwrap();
                if stdout {
                    captured.total_out += read;
                    if captured.stdout.len() < limit {
                        let take = (limit - captured.stdout.len()).min(read);
                        captured.stdout.extend_from_slice(&chunk[..take]);
                    }
                } else {
                    captured.total_err += read;
                    if captured.stderr.len() < limit {
                        let take = (limit - captured.stderr.len()).min(read);
                        captured.stderr.extend_from_slice(&chunk[..take]);
                    }
                }
            }
            Err(_) => break,
        }
    }
}

fn clean_output(text: &str) -> String {
    text.lines()
        .filter(|line| !line.starts_with("__PALICODE_CWD__"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_string()
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m{}s", seconds / 60, seconds % 60)
    }
}

pub struct ProcessOutputTool;

#[async_trait]
impl Tool for ProcessOutputTool {
    fn name(&self) -> &'static str {
        "process_output"
    }

    fn description(&self) -> &'static str {
        "Read captured stdout/stderr from a background process, optionally waiting for it to finish."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "id": {"type": "string", "description": "Process id returned by run_shell."},
                "wait_secs": {
                    "type": "integer", "minimum": 0, "maximum": 120,
                    "description": "Wait up to this many seconds for completion. Default 0."
                }
            }),
            &["id"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let id = required_str(&args, "id")?;
        let wait = optional_u64(&args, "wait_secs")?.unwrap_or(0).min(120);
        let Some(snapshot) = ctx.processes.snapshot(id, Duration::from_secs(wait)).await else {
            bail!("unknown background process '{id}'");
        };
        let stdout_text = if snapshot.stdout.is_empty() {
            "(empty)".to_string()
        } else {
            clean_output(&snapshot.stdout)
        };
        let stderr_text = if snapshot.stderr.is_empty() {
            "(empty)".to_string()
        } else {
            snapshot.stderr.trim_end().to_string()
        };
        if snapshot.info.status.running() {
            return Ok(ToolOutput::text(format!(
                "process {} still running ({:.1}s)\n--- stdout ---\n{}\n--- stderr ---\n{}",
                id,
                snapshot.info.started.elapsed().as_secs_f64(),
                stdout_text,
                stderr_text
            )));
        }
        let mut output = format!(
            "process {} {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            id,
            snapshot.info.status.label(),
            stdout_text,
            stderr_text
        );
        if snapshot.stdout_truncated {
            output.push_str("\n(stdout truncated)");
        }
        if snapshot.stderr_truncated {
            output.push_str("\n(stderr truncated)");
        }
        Ok(ToolOutput::text(output))
    }
}

pub struct ProcessStopTool;

#[async_trait]
impl Tool for ProcessStopTool {
    fn name(&self) -> &'static str {
        "process_stop"
    }

    fn description(&self) -> &'static str {
        "Stop a background process and its process group."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "id": {"type": "string", "description": "Process id returned by run_shell."}
            }),
            &["id"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let id = required_str(&args, "id")?;
        let info = ctx.processes.stop(id)?;
        Ok(ToolOutput::text(format!(
            "process {} ({}) stopped",
            id, info.command
        )))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn command(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        command
    }

    #[tokio::test]
    async fn captures_and_stops_background_processes() {
        let registry = ProcessRegistry::new();
        let id = registry
            .spawn(
                command("printf hi; sleep 10"),
                "sleep".to_string(),
                ".".to_string(),
                None,
                1024,
            )
            .unwrap();
        let snapshot = registry
            .snapshot(&id, Duration::from_millis(300))
            .await
            .unwrap();
        assert!(snapshot.info.status.running());
        assert_eq!(snapshot.stdout, "hi");
        registry.stop(&id).unwrap();
        let snapshot = registry
            .snapshot(&id, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(!snapshot.info.status.running());
    }

    #[tokio::test]
    async fn reports_completion_once() {
        let registry = ProcessRegistry::new();
        let id = registry
            .spawn(
                command("exit 3"),
                "quick".to_string(),
                ".".to_string(),
                None,
                1024,
            )
            .unwrap();
        let _ = registry
            .snapshot(&id, Duration::from_secs(2))
            .await
            .unwrap();
        let first = registry.take_completions();
        assert_eq!(first.len(), 1);
        assert!(first[0].contains(&id));
        assert!(registry.take_completions().is_empty());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn stops_a_powershell_process_tree() {
        let registry = ProcessRegistry::new();
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"]);
        let id = registry
            .spawn(command, "sleep".to_string(), ".".to_string(), None, 1024)
            .unwrap();
        let stopped = registry.stop(&id).unwrap();
        assert!(!stopped.status.running());
    }
}
