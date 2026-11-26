//! Child-process execution with output capture, truncation, and group kill.

use anyhow::{Context, Result};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

#[derive(Debug)]
pub struct ProcessOutput {
    pub status: Option<ExitStatus>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl ProcessOutput {
    pub fn exit_code(&self) -> Option<i32> {
        self.status.and_then(|status| status.code())
    }

    pub fn success(&self) -> bool {
        !self.timed_out && self.status.map(|status| status.success()).unwrap_or(false)
    }
}

#[derive(Default)]
struct Sink {
    data: Vec<u8>,
    total: usize,
}

/// Run a command, capturing stdout/stderr up to `max_bytes` per stream.
///
/// The child is placed in its own process group on Unix so a timeout kills
/// grandchildren too.
pub async fn run(command: Command, limit: Duration, max_bytes: usize) -> Result<ProcessOutput> {
    run_with_stdin(command, limit, max_bytes, None).await
}

/// Observer receiving raw stdout/stderr chunks as they arrive.
pub type OutputObserver = Arc<dyn Fn(super::OutputStream, &[u8]) + Send + Sync>;

/// Like [`run`], optionally feeding `stdin` bytes to the child (then closing
/// its stdin so programs waiting on EOF proceed).
pub async fn run_with_stdin(
    command: Command,
    limit: Duration,
    max_bytes: usize,
    stdin_input: Option<&[u8]>,
) -> Result<ProcessOutput> {
    run_with_stdin_observed(command, limit, max_bytes, stdin_input, None).await
}

pub async fn run_with_stdin_observed(
    mut command: Command,
    limit: Duration,
    max_bytes: usize,
    stdin_input: Option<&[u8]>,
    observer: Option<OutputObserver>,
) -> Result<ProcessOutput> {
    if stdin_input.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().with_context(|| "cannot spawn command")?;
    let pid = child.id();
    let job = assign_job(&child);
    #[cfg(not(windows))]
    let _ = &job;

    let mut stdin_task: Option<tokio::task::JoinHandle<std::io::Result<()>>> = None;
    if let Some(input) = stdin_input {
        let mut stdin = child.stdin.take().context("cannot capture command stdin")?;
        let payload = input.to_vec();
        stdin_task = Some(tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(&payload).await?;
            stdin.shutdown().await
        }));
    }

    let stdout = child
        .stdout
        .take()
        .context("cannot capture command stdout")?;
    let stderr = child
        .stderr
        .take()
        .context("cannot capture command stderr")?;

    let out_sink = Arc::new(Mutex::new(Sink::default()));
    let err_sink = Arc::new(Mutex::new(Sink::default()));
    let out_observer = observer.clone();
    let err_observer = observer;
    let out_task = tokio::spawn(drain(
        stdout,
        out_sink.clone(),
        max_bytes,
        out_observer,
        super::OutputStream::Stdout,
    ));
    let err_task = tokio::spawn(drain(
        stderr,
        err_sink.clone(),
        max_bytes,
        err_observer,
        super::OutputStream::Stderr,
    ));

    let (status, timed_out) = match timeout(limit, child.wait()).await {
        Ok(result) => (Some(result.context("cannot wait for command")?), false),
        Err(_) => {
            #[cfg(windows)]
            if let Some(job) = &job {
                job.terminate();
            }
            kill_tree(&mut child, pid).await;
            (None, true)
        }
    };

    // Give readers a moment to finish; the buffers are shared, so a stuck
    // grandchild holding a pipe open cannot lose what was already read.
    let _ = timeout(Duration::from_secs(3), async {
        if let Some(stdin_task) = stdin_task {
            let _ = stdin_task.await;
        }
        let _ = out_task.await;
        let _ = err_task.await;
    })
    .await;

    let out = out_sink.lock().unwrap();
    let err = err_sink.lock().unwrap();

    Ok(ProcessOutput {
        status,
        timed_out,
        stdout: String::from_utf8_lossy(&out.data).to_string(),
        stderr: String::from_utf8_lossy(&err.data).to_string(),
        stdout_truncated: out.total > out.data.len(),
        stderr_truncated: err.total > err.data.len(),
    })
}

async fn drain<R: AsyncRead + Unpin>(
    mut reader: R,
    sink: Arc<Mutex<Sink>>,
    limit: usize,
    observer: Option<OutputObserver>,
    stream: super::OutputStream,
) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                if let Some(observer) = &observer {
                    observer(stream, &chunk[..read]);
                }
                let mut sink = sink.lock().unwrap();
                sink.total += read;
                if sink.data.len() < limit {
                    let take = (limit - sink.data.len()).min(read);
                    sink.data.extend_from_slice(&chunk[..take]);
                }
            }
            Err(_) => break,
        }
    }
}

#[cfg(windows)]
pub(crate) fn assign_job(child: &tokio::process::Child) -> Option<crate::tools::winjob::Job> {
    let job = crate::tools::winjob::Job::create()?;
    match child.id() {
        Some(pid) if job.assign_pid(pid) => Some(job),
        _ => None,
    }
}

#[cfg(not(windows))]
fn assign_job(_child: &tokio::process::Child) -> Option<()> {
    None
}

async fn kill_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Negative pid targets the whole process group.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(5), child.wait()).await;
    #[cfg(not(unix))]
    let _ = pid;
}

/// Fail early when a binary is not on PATH (used by tests to skip git).
#[cfg(test)]
pub fn command_exists(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_output_and_status() {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("printf 'hello'; printf 'oops' >&2; exit 3");
        let output = run(command, Duration::from_secs(5), 1_000).await.unwrap();
        assert_eq!(output.stdout, "hello");
        assert_eq!(output.stderr, "oops");
        assert_eq!(output.exit_code(), Some(3));
        assert!(!output.timed_out);
    }

    #[tokio::test]
    async fn kills_on_timeout() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("sleep 10");
        let output = run(command, Duration::from_millis(150), 1_000)
            .await
            .unwrap();
        assert!(output.timed_out);
        assert!(output.status.is_none());
    }

    #[tokio::test]
    async fn truncates_large_output() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("printf 'aaaaaaaaaaaaaaaaaaaa'");
        let output = run(command, Duration::from_secs(5), 5).await.unwrap();
        assert_eq!(output.stdout, "aaaaa");
        assert!(output.stdout_truncated);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn runs_powershell_under_a_job_object() {
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-Command", "Write-Output hi"]);
        let output = run(command, Duration::from_secs(10), 1024).await.unwrap();
        assert!(output.stdout.contains("hi"), "{}", output.stdout);
        assert!(output.success());
    }
}
