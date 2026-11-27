//! `palicode bench` — reproducible smoke-suite evaluation.
//!
//! Tasks are TOML manifests under `bench/suites/<suite>/<task>/task.toml` with
//! a fixture directory. Each task runs in a fresh temp copy with a pinned
//! model, then the task's command decides pass/fail.

use crate::agent::AgentSession;
use crate::config::{ApprovalMode, Config};
use crate::provider;
use crate::tools::ToolContext;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::warn;

#[derive(Debug, Clone, Deserialize)]
struct TaskManifest {
    id: String,
    description: String,
    #[serde(default = "default_fixture")]
    fixture: String,
    command: String,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
    #[serde(default)]
    language: String,
}

fn default_fixture() -> String {
    "fixture".to_string()
}

fn default_timeout() -> u64 {
    180
}

#[derive(Debug, Clone)]
struct Task {
    manifest: TaskManifest,
    dir: PathBuf,
}

impl Task {
    fn fixture_dir(&self) -> PathBuf {
        self.dir.join(&self.manifest.fixture)
    }
}

#[derive(Debug, Serialize)]
struct TaskResult {
    id: String,
    language: String,
    passed: bool,
    duration_ms: u128,
    tool_calls: usize,
    command: String,
    error: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    config: &Config,
    provider_name: Option<&str>,
    model: Option<&str>,
    suite: &str,
    json: bool,
    list: bool,
    check: bool,
    filter: Option<&str>,
) -> Result<i32> {
    let suite_dir = find_suite(suite)?;
    let mut tasks = load_tasks(&suite_dir)?;
    if let Some(filter) = filter {
        tasks.retain(|task| task.manifest.id.contains(filter));
    }
    if tasks.is_empty() {
        bail!("no tasks found in {}", suite_dir.display());
    }
    if list {
        for task in &tasks {
            println!(
                "{}\t{}\t{}",
                task.manifest.id, task.manifest.language, task.manifest.description
            );
        }
        return Ok(0);
    }
    if check {
        for task in &tasks {
            let fixture = task.fixture_dir();
            if !fixture.is_dir() {
                bail!(
                    "task '{}' is missing fixture directory {}",
                    task.manifest.id,
                    fixture.display()
                );
            }
            if task.manifest.command.trim().is_empty() {
                bail!("task '{}' has an empty command", task.manifest.id);
            }
        }
        let mut rust = 0;
        let mut js = 0;
        let mut python = 0;
        for task in &tasks {
            match task.manifest.language.as_str() {
                "rust" => rust += 1,
                "js" | "javascript" | "ts" | "typescript" => js += 1,
                "python" => python += 1,
                _ => {}
            }
        }
        println!(
            "{}: {} tasks ({} rust, {} js/ts, {} python), all fixtures present",
            suite,
            tasks.len(),
            rust,
            js,
            python
        );
        return Ok(0);
    }

    let resolved = provider::resolve(config, provider_name, model).await?;
    let model = resolved.model.clone();
    let provider = resolved.provider;
    let mut results = Vec::new();
    println!(
        "suite {suite}: {} tasks, model {}/{}",
        tasks.len(),
        provider.name(),
        model
    );
    for task in tasks {
        results.push(run_task(config, provider.clone(), &model, &task, json).await);
    }
    let passed = results.iter().filter(|result| result.passed).count();
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    }
    println!(
        "{}/{} passed ({} failed)",
        passed,
        results.len(),
        results.len() - passed
    );
    Ok(if passed == results.len() { 0 } else { 1 })
}

async fn run_task(
    config: &Config,
    provider: std::sync::Arc<dyn provider::Provider>,
    model: &str,
    task: &Task,
    json: bool,
) -> TaskResult {
    let started = Instant::now();
    let temp = match TempDir::create() {
        Ok(temp) => temp,
        Err(error) => {
            return failed(task, started, format!("cannot create temp dir: {error:#}"));
        }
    };
    if let Err(error) = copy_dir(&task.fixture_dir(), temp.path()) {
        return failed(task, started, format!("cannot copy fixture: {error:#}"));
    }
    let mut bench_config = config.clone();
    bench_config.general.approval_mode = ApprovalMode::FullAuto;
    bench_config.general.verify_command = None;
    bench_config.general.handoff_on_exit = false;
    if bench_config.general.max_steps == 0 {
        bench_config.general.max_steps = 36;
    } else {
        bench_config.general.max_steps = bench_config.general.max_steps.min(36);
    }
    let ctx = match ToolContext::from_config_full(
        temp.path(),
        &bench_config.tools,
        &bench_config.web,
        &bench_config.lsp,
        &bench_config.sandbox,
        &bench_config.mcp,
        bench_config.project_trusted,
    ) {
        Ok(ctx) => ctx,
        Err(error) => return failed(task, started, format!("cannot create context: {error:#}")),
    };
    let (registry, profile) =
        crate::agent::profile::registry_for(&bench_config, temp.path(), provider.name(), model);
    let mut session = AgentSession::new(provider, model.to_string(), registry, ctx, &bench_config);
    session.set_session_id(format!("bench-{}", task.manifest.id));
    let mut sink = |_event| {};
    let timeout = Duration::from_secs(task.manifest.timeout_secs.max(10));
    let turn = tokio::time::timeout(
        timeout,
        session.run_turn(&task.manifest.description, &mut sink),
    )
    .await;
    let mut error = None;
    let tool_calls = match turn {
        Ok(Ok(result)) => result.tool_calls,
        Ok(Err(err)) => {
            error = Some(format!("agent turn failed: {err:#}"));
            0
        }
        Err(_) => {
            error = Some(format!("agent turn timed out after {}s", timeout.as_secs()));
            0
        }
    };
    let verification =
        tokio::time::timeout(timeout, session.run_verification(&task.manifest.command)).await;
    let (passed, detail) = match verification {
        Ok(Ok(outcome)) => (outcome.success, outcome.detail),
        Ok(Err(err)) => (false, format!("command could not run: {err:#}")),
        Err(_) => (
            false,
            format!("command timed out after {}s", timeout.as_secs()),
        ),
    };
    if let Some(turn_error) = &error {
        warn!(task = %task.manifest.id, error = %turn_error, "bench turn issue");
    }
    let result = TaskResult {
        id: task.manifest.id.clone(),
        language: task.manifest.language.clone(),
        passed,
        duration_ms: started.elapsed().as_millis(),
        tool_calls,
        command: task.manifest.command.clone(),
        error: if error.is_some() {
            error
        } else if passed {
            None
        } else {
            Some(detail)
        },
    };
    if !json {
        println!(
            "{} {} · {:.1}s · profile {} · {} tool calls{}",
            if result.passed { "PASS" } else { "FAIL" },
            result.id,
            result.duration_ms as f64 / 1000.0,
            profile,
            result.tool_calls,
            result
                .error
                .as_deref()
                .map(|error| format!(" · {}", crate::util::text::one_line(error, 160)))
                .unwrap_or_default()
        );
    }
    result
}

fn failed(task: &Task, started: Instant, error: String) -> TaskResult {
    TaskResult {
        id: task.manifest.id.clone(),
        language: task.manifest.language.clone(),
        passed: false,
        duration_ms: started.elapsed().as_millis(),
        tool_calls: 0,
        command: task.manifest.command.clone(),
        error: Some(error),
    }
}

fn find_suite(suite: &str) -> Result<PathBuf> {
    if let Some(base) = std::env::var_os("PALICODE_BENCH_DIR") {
        let path = PathBuf::from(base).join(suite);
        if path.is_dir() {
            return Ok(path);
        }
    }
    let mut root = std::env::current_dir()?;
    for _ in 0..5 {
        let path = root.join("bench").join("suites").join(suite);
        if path.is_dir() {
            return Ok(path);
        }
        if !root.pop() {
            break;
        }
    }
    bail!("suite '{suite}' not found (looked under bench/suites and $PALICODE_BENCH_DIR)")
}

fn load_tasks(suite_dir: &Path) -> Result<Vec<Task>> {
    let mut tasks = Vec::new();
    for entry in std::fs::read_dir(suite_dir)
        .with_context(|| format!("cannot read {}", suite_dir.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let manifest_path = entry.path().join("task.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("cannot read {}", manifest_path.display()))?;
        let manifest: TaskManifest = toml::from_str(&text)
            .with_context(|| format!("invalid {}", manifest_path.display()))?;
        tasks.push(Task {
            manifest,
            dir: entry.path(),
        });
    }
    tasks.sort_by(|left, right| left.manifest.id.cmp(&right.manifest.id));
    let mut ids = std::collections::HashSet::new();
    for task in &tasks {
        if !ids.insert(task.manifest.id.clone()) {
            bail!("duplicate task id '{}'", task.manifest.id);
        }
    }
    Ok(tasks)
}

fn copy_dir(source: &Path, destination: &Path) -> Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in
        std::fs::read_dir(source).with_context(|| format!("cannot read {}", source.display()))?
    {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn create() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "palicode-bench-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn loads_and_validates_manifests() {
        let dir = tempdir().unwrap();
        let task = dir.path().join("example");
        std::fs::create_dir_all(task.join("fixture")).unwrap();
        std::fs::write(
            task.join("task.toml"),
            r#"
id = "example"
description = "do the thing"
command = "true"
language = "rust"
"#,
        )
        .unwrap();
        let tasks = load_tasks(dir.path()).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].manifest.timeout_secs, 180);
        assert_eq!(tasks[0].manifest.fixture, "fixture");
    }

    #[test]
    fn rejects_duplicate_ids() {
        let dir = tempdir().unwrap();
        for name in ["a", "b"] {
            let task = dir.path().join(name);
            std::fs::create_dir_all(task.join("fixture")).unwrap();
            std::fs::write(
                task.join("task.toml"),
                "id = \"same\"\ndescription = \"x\"\ncommand = \"true\"\n",
            )
            .unwrap();
        }
        assert!(load_tasks(dir.path()).is_err());
    }

    #[test]
    fn copies_fixture_trees() {
        let source = tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("nested")).unwrap();
        std::fs::write(source.path().join("a.txt"), "a").unwrap();
        std::fs::write(source.path().join("nested/b.txt"), "b").unwrap();
        let destination = tempdir().unwrap();
        copy_dir(source.path(), destination.path()).unwrap();
        assert!(destination.path().join("a.txt").is_file());
        assert!(destination.path().join("nested/b.txt").is_file());
    }
}
