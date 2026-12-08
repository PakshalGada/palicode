//! Subagent delegation tools (`task` and `task_dag`).
//!
//! The runner lives in the agent layer because it needs a provider. By default
//! a delegated subagent is read-only research; named agent definitions can
//! grant their own tools, and `worktree` runs a mutating agent in a throwaway
//! git worktree.

use super::{Tool, ToolContext, ToolOutput, required_str, schema_object};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, Default)]
pub struct SubagentRequest {
    pub description: String,
    pub prompt: String,
    /// Named agent definition from `.palicode/agents/*.md`.
    pub agent: Option<String>,
    pub model: Option<String>,
    /// Overrides the agent definition's tool list for this run.
    pub allowed_tools: Vec<String>,
    /// Optional system prompt override (skills/agents).
    pub system_prompt: Option<String>,
    pub background: bool,
    /// Continue an earlier sidechain by id instead of starting fresh.
    pub continue_from: Option<String>,
    /// Run in a throwaway git worktree.
    pub worktree: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SubagentOutput {
    pub summary: String,
    pub steps: usize,
    pub tool_calls: usize,
    pub id: String,
    pub background: bool,
    pub transcript_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Deliver at the next safe point in the current turn.
    Steer,
    /// Deliver after the current turn completes.
    Queue,
    /// Interrupt the current turn, then deliver immediately.
    Interject,
}

impl Delivery {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "steer" => Some(Self::Steer),
            "queue" | "queued" | "next" => Some(Self::Queue),
            "interject" | "interrupt" | "urgent" => Some(Self::Interject),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SubagentInfo {
    pub id: String,
    pub description: String,
    pub agent: Option<String>,
    pub model: String,
    pub status: String,
    pub summary: Option<String>,
    pub transcript_path: Option<String>,
    pub worktree: Option<String>,
}

#[async_trait]
pub trait SubagentRunner: Send + Sync {
    async fn run(&self, request: SubagentRequest) -> Result<SubagentOutput>;

    /// Completed background agents since the last call.
    fn take_notifications(&self) -> Vec<String> {
        Vec::new()
    }

    /// Continue a sidechain with another prompt.
    async fn continue_agent(&self, id: &str, prompt: &str) -> Result<SubagentOutput> {
        let _ = (id, prompt);
        bail!("this subagent runner does not support continuation")
    }

    /// Live subagents known to this runner.
    fn list(&self) -> Vec<SubagentInfo> {
        Vec::new()
    }

    /// Send a message to a running child.
    fn send(&self, id: &str, message: &str, delivery: Delivery) -> Result<()> {
        let _ = (id, message, delivery);
        bail!("this subagent runner does not support messaging")
    }

    /// Stop a running child.
    fn stop(&self, id: &str) -> Result<()> {
        let _ = id;
        bail!("this subagent runner does not support stopping children")
    }

    /// Wait for a child to finish.
    async fn wait(&self, id: &str, timeout: std::time::Duration) -> Result<SubagentOutput> {
        let _ = (id, timeout);
        bail!("this subagent runner does not support waiting")
    }

    /// Read a persisted sidechain transcript.
    #[allow(dead_code)]
    fn transcript(&self, id: &str) -> Option<Vec<String>> {
        let _ = id;
        None
    }
}

pub struct TaskTool;

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &'static str {
        "task"
    }

    fn description(&self) -> &'static str {
        "Delegate a self-contained task to a subagent. Built-in agents: `explore` \
         (read-only research; reports path:line findings) and `general` (full toolset; \
         implements and verifies a task — delegating it counts as a mutating action). \
         By default (no `agent`) the subagent is a read-only research agent that can \
         read, search and inspect git but cannot modify the workspace. Pass `agent` to \
         select a named definition from .palicode/agents with its own tools and policy, \
         or set `worktree` to run a mutating agent in a throwaway git worktree. The \
         subagent cannot see this conversation, so include every path, constraint and \
         expected report format in `prompt`."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "description": {
                    "type": "string",
                    "description": "Short label shown in logs, e.g. 'find config loading'."
                },
                "prompt": {
                    "type": "string",
                    "description": "Complete, self-contained task for the subagent, including paths and what to report."
                },
                "agent": {
                    "type": "string",
                    "description": "Optional named agent definition from .palicode/agents; it supplies its own tools and policy."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override for this subagent."
                },
                "allowed_tools": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional tool allowlist overriding the agent definition for this run."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "Optional full system-prompt override for this subagent."
                },
                "background": {
                    "type": "boolean",
                    "description": "Start the agent in the background and return an id immediately."
                },
                "continue_from": {
                    "type": "string",
                    "description": "Continue an earlier sidechain by agent id."
                },
                "worktree": {
                    "type": "boolean",
                    "description": "Run in a throwaway git worktree; the main tree is untouched."
                }
            }),
            &["description", "prompt"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let description = required_str(&args, "description")?.trim().to_string();
        let prompt = required_str(&args, "prompt")?.trim().to_string();
        if description.is_empty() || prompt.is_empty() {
            bail!("description and prompt must not be empty");
        }

        let runner = ctx
            .subagent
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("subagents are not available in this context"))?;
        let agent_name = args
            .get("agent")
            .and_then(Value::as_str)
            .map(str::to_string);
        let background = args
            .get("background")
            .and_then(Value::as_bool)
            .or_else(|| {
                let name = agent_name.as_deref()?;
                ctx.agents
                    .lock()
                    .ok()
                    .and_then(|agents| agents.get(name).map(|agent| agent.background))
            })
            .unwrap_or(false);
        let worktree = args
            .get("worktree")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let request = SubagentRequest {
            description: description.clone(),
            prompt,
            agent: agent_name,
            model: args
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            allowed_tools: args
                .get("allowed_tools")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            system_prompt: args
                .get("system_prompt")
                .and_then(Value::as_str)
                .map(str::to_string),
            background,
            continue_from: args
                .get("continue_from")
                .and_then(Value::as_str)
                .map(str::to_string),
            worktree,
        };
        let result = if let Some(id) = &request.continue_from {
            runner.continue_agent(id, &request.prompt).await?
        } else {
            runner.run(request).await?
        };

        if result.background {
            return Ok(ToolOutput::text(format!(
                "Started background agent '{}' (id {}). It will report back when finished; use task with continue_from=\"{}\" for a follow-up.",
                description, result.id, result.id
            )));
        }
        let summary = if result.summary.trim().is_empty() {
            "(subagent produced no final answer)".to_string()
        } else {
            result.summary.trim().to_string()
        };
        let mut suffix = if result.id.is_empty() {
            String::new()
        } else {
            format!(" id={}", result.id)
        };
        if let Some(path) = &result.transcript_path {
            suffix.push_str(&format!(" transcript={path}"));
        }
        Ok(ToolOutput::text(format!(
            "Subagent '{description}' finished ({} steps, {} tool calls{}):\n{summary}",
            result.steps, result.tool_calls, suffix
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use crate::tools::Tool;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::tempdir;

    struct FakeRunner;

    #[async_trait]
    impl SubagentRunner for FakeRunner {
        async fn run(&self, request: SubagentRequest) -> Result<SubagentOutput> {
            assert_eq!(request.description, "research");
            Ok(SubagentOutput {
                summary: "Found it in src/a.rs".to_string(),
                steps: 2,
                tool_calls: 3,
                ..SubagentOutput::default()
            })
        }
    }

    fn context(root: &Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    #[tokio::test]
    async fn fails_without_a_runner() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let err = TaskTool
            .execute(
                json!({"description": "research", "prompt": "find it"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not available"));
    }

    struct ConcurrentRunner {
        active: Arc<std::sync::atomic::AtomicUsize>,
        max_active: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl SubagentRunner for ConcurrentRunner {
        async fn run(&self, request: SubagentRequest) -> Result<SubagentOutput> {
            use std::sync::atomic::Ordering;
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(SubagentOutput {
                summary: format!("finished {}", request.description),
                steps: 1,
                tool_calls: 0,
                id: format!("agent-{}", request.description),
                transcript_path: Some(format!("/tmp/{}.json", request.description)),
                ..SubagentOutput::default()
            })
        }
    }

    #[tokio::test]
    async fn runs_independent_dag_tasks_concurrently() {
        let dir = tempdir().unwrap();
        let mut ctx = context(dir.path());
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        ctx.subagent = Some(Arc::new(ConcurrentRunner {
            active: active.clone(),
            max_active: max_active.clone(),
        }));

        let output = TaskDagTool
            .execute(
                json!({
                    "tasks": [
                        {"id": "a", "description": "task a", "prompt": "do a"},
                        {"id": "b", "description": "task b", "prompt": "do b"},
                        {"id": "c", "description": "task c", "prompt": "do c", "depends_on": ["a", "b"]}
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("3 succeeded"));
        assert!(output.content.contains("[a] ✓"));
        assert!(output.content.contains("[c] ✓"));
        assert!(output.content.contains("agent agent-task a"));
        assert!(output.content.contains("transcript=/tmp/task a.json"));
        assert!(max_active.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn rejects_dag_cycles_and_missing_dependencies() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let cycle = TaskDagTool
            .execute(
                json!({
                    "tasks": [
                        {"id": "a", "description": "a", "prompt": "a", "depends_on": ["b"]},
                        {"id": "b", "description": "b", "prompt": "b", "depends_on": ["a"]}
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(cycle.to_string().contains("cycle"));

        let missing = TaskDagTool
            .execute(
                json!({"tasks": [{"id": "a", "description": "a", "prompt": "a", "depends_on": ["x"]}]}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("unknown task"));
    }

    #[tokio::test]
    async fn delegates_to_the_runner() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        ctx.subagent = Some(Arc::new(FakeRunner));
        let output = TaskTool
            .execute(
                json!({"description": "research", "prompt": "find it"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("Found it in src/a.rs"));
        assert!(output.content.contains("2 steps"));
    }

    struct CapturingRunner(Arc<std::sync::Mutex<Option<SubagentRequest>>>);

    #[async_trait]
    impl SubagentRunner for CapturingRunner {
        async fn run(&self, request: SubagentRequest) -> Result<SubagentOutput> {
            *self.0.lock().unwrap() = Some(request);
            Ok(SubagentOutput::default())
        }
    }

    #[tokio::test]
    async fn forwards_system_prompt_override() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        let captured = Arc::new(std::sync::Mutex::new(None));
        ctx.subagent = Some(Arc::new(CapturingRunner(Arc::clone(&captured))));
        TaskTool
            .execute(
                json!({
                    "description": "research",
                    "prompt": "find it",
                    "system_prompt": "CUSTOM PROMPT",
                    "allowed_tools": ["read_file"]
                }),
                &ctx,
            )
            .await
            .unwrap();
        let request = captured.lock().unwrap().clone().unwrap();
        assert_eq!(request.system_prompt.as_deref(), Some("CUSTOM PROMPT"));
        assert_eq!(request.allowed_tools, vec!["read_file".to_string()]);
    }

    #[test]
    fn task_schema_declares_advanced_options() {
        let schema = serde_json::to_value(TaskTool.schema()).unwrap();
        let properties = &schema["properties"];
        assert_eq!(properties["allowed_tools"]["type"], "array");
        assert_eq!(properties["allowed_tools"]["items"]["type"], "string");
        assert_eq!(properties["system_prompt"]["type"], "string");
        // Round-trip keeps the declared advanced options.
        let text = serde_json::to_string(&schema).unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert!(parsed["properties"].get("allowed_tools").is_some());
        assert!(parsed["properties"].get("system_prompt").is_some());

        let description = TaskTool.description();
        assert!(description.contains("read-only"));
        assert!(description.contains("agent"));
        assert!(description.contains("worktree"));
        assert!(description.contains("self-contained"));
    }
}

#[derive(Debug, Clone, Deserialize)]
struct DagTaskSpec {
    id: String,
    description: String,
    prompt: String,
    #[serde(default)]
    depends_on: Vec<String>,
}

pub struct TaskDagTool;

#[async_trait]
impl Tool for TaskDagTool {
    fn name(&self) -> &'static str {
        "task_dag"
    }

    fn description(&self) -> &'static str {
        "Run several read-only research subagents in parallel with dependency ordering. \
         Tasks with no remaining dependencies run concurrently; a failed dependency skips \
         its dependents. Use this to explore independent areas of the codebase quickly."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "tasks": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 8,
                    "description": "DAG nodes. Independent nodes run concurrently.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string", "description": "Unique task id."},
                            "description": {"type": "string"},
                            "prompt": {"type": "string", "description": "Self-contained task for the subagent."},
                            "depends_on": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "Task ids that must finish successfully first."
                            }
                        },
                        "required": ["id", "description", "prompt"],
                        "additionalProperties": false
                    }
                }
            }),
            &["tasks"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let tasks: Vec<DagTaskSpec> = serde_json::from_value(
            args.get("tasks")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing required array argument 'tasks'"))?,
        )
        .context("invalid task DAG")?;
        validate_dag(&tasks)?;
        let runner = ctx
            .subagent
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("subagents are not available in this context"))?
            .clone();

        let mut pending: std::collections::HashMap<String, DagTaskSpec> = tasks
            .into_iter()
            .map(|task| (task.id.clone(), task))
            .collect();
        let mut results: std::collections::HashMap<String, Result<SubagentOutput, String>> =
            std::collections::HashMap::new();
        let mut order: Vec<String> = Vec::new();

        while !pending.is_empty() {
            let mut ready = Vec::new();
            let mut blocked = Vec::new();
            for task in pending.values() {
                let mut missing = false;
                let mut failed = false;
                for dependency in &task.depends_on {
                    match results.get(dependency) {
                        None => missing = true,
                        Some(Err(_)) => failed = true,
                        Some(Ok(_)) => {}
                    }
                }
                if failed {
                    blocked.push(task.id.clone());
                } else if !missing {
                    ready.push(task.clone());
                }
            }
            if ready.is_empty() && blocked.is_empty() {
                anyhow::bail!("task DAG contains a cycle");
            }
            for id in blocked {
                pending.remove(&id);
                results.insert(
                    id.clone(),
                    Err("dependency failed or was skipped".to_string()),
                );
                order.push(id);
            }
            if ready.is_empty() {
                continue;
            }
            ready.sort_by(|left, right| left.id.cmp(&right.id));
            let futures = ready.iter().map(|task| {
                let runner = runner.clone();
                let request = SubagentRequest {
                    description: task.description.clone(),
                    prompt: task.prompt.clone(),
                    ..SubagentRequest::default()
                };
                async move {
                    let result = runner.run(request).await.map_err(|err| format!("{err:#}"));
                    (task.id.clone(), result)
                }
            });
            let outputs = futures_util::future::join_all(futures).await;
            for (id, result) in outputs {
                pending.remove(&id);
                results.insert(id.clone(), result);
                order.push(id);
            }
        }

        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut rendered = String::new();
        for id in order {
            match results.get(&id) {
                Some(Ok(output)) => {
                    succeeded += 1;
                    let mut line = format!(
                        "[{id}] ✓ ({} steps, {} tool calls, agent {}) ",
                        output.steps, output.tool_calls, output.id
                    );
                    if let Some(path) = &output.transcript_path {
                        line.push_str(&format!("transcript={path} "));
                    }
                    line.push_str(&crate::util::text::truncate_middle(
                        &output.summary.trim().replace('\n', " "),
                        800,
                    ));
                    rendered.push_str(&line);
                    rendered.push('\n');
                }
                Some(Err(error)) => {
                    failed += 1;
                    rendered.push_str(&format!("[{id}] ✗ {error}\n"));
                }
                None => {}
            }
        }
        Ok(ToolOutput::text(format!(
            "Task DAG finished: {succeeded} succeeded, {failed} failed/skipped.\n{rendered}"
        )))
    }
}

fn validate_dag(tasks: &[DagTaskSpec]) -> Result<()> {
    if tasks.is_empty() {
        anyhow::bail!("task DAG must contain at least one task");
    }
    if tasks.len() > 8 {
        anyhow::bail!("task DAG supports at most 8 tasks");
    }
    let mut ids = std::collections::HashSet::new();
    for task in tasks {
        if task.id.trim().is_empty() {
            anyhow::bail!("task id must not be empty");
        }
        if !ids.insert(task.id.clone()) {
            anyhow::bail!("duplicate task id '{}'", task.id);
        }
        if task.description.trim().is_empty() || task.prompt.trim().is_empty() {
            anyhow::bail!("task '{}' has an empty description or prompt", task.id);
        }
    }
    for task in tasks {
        for dependency in &task.depends_on {
            if dependency == &task.id {
                anyhow::bail!("task '{}' depends on itself", task.id);
            }
            if !ids.contains(dependency) {
                anyhow::bail!(
                    "task '{}' depends on unknown task '{}'",
                    task.id,
                    dependency
                );
            }
        }
    }

    // Kahn's algorithm catches cycles before any subagent runs.
    let mut indegree: std::collections::HashMap<&str, usize> = tasks
        .iter()
        .map(|task| (task.id.as_str(), task.depends_on.len()))
        .collect();
    let mut ready: Vec<&str> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut visited = 0usize;
    while let Some(id) = ready.pop() {
        visited += 1;
        for task in tasks
            .iter()
            .filter(|task| task.depends_on.iter().any(|dep| dep == id))
        {
            if let Some(degree) = indegree.get_mut(task.id.as_str()) {
                *degree -= 1;
                if *degree == 0 {
                    ready.push(task.id.as_str());
                }
            }
        }
    }
    if visited != tasks.len() {
        anyhow::bail!("task DAG contains a cycle");
    }
    Ok(())
}
