//! Dependency-aware workflows built on the subagent runner.
//!
//! A workflow is a TOML file:
//!
//! ```toml
//! name = "review"
//! description = "Review and verify the current branch"
//!
//! [[steps]]
//! name = "inspect"
//! prompt = "Inspect the working tree for bugs."
//!
//! [[steps]]
//! name = "verify"
//! prompt = "Verify the findings from inspect."
//! depends_on = ["inspect"]
//! ```
//!
//! Ready steps run concurrently. A failed step skips its dependents; independent
//! branches continue.

use crate::agent::subagent::SessionSubagentRunner;
use crate::config::Config;
use crate::event::EventBus;
use crate::provider::Provider;
use crate::tools::ToolRegistry;
use crate::tools::task::{SubagentRequest, SubagentRunner};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Workflow {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Maximum number of delegated agents this run may start.
    #[serde(default = "default_agent_budget")]
    pub agent_budget: usize,
    /// Maximum number of steps launched at once.
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
}

fn default_agent_budget() -> usize {
    128
}

fn default_max_parallel() -> usize {
    4
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkflowStep {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub prompt: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub worktree: bool,
    /// Optional phase label. Phases run in first-appearance order.
    #[serde(default)]
    pub phase: String,
}

#[derive(Debug, Default)]
pub struct WorkflowControl {
    paused: AtomicBool,
    stopped: AtomicBool,
}

#[derive(Debug, Clone)]
pub struct ActiveWorkflow {
    pub id: String,
    pub name: String,
    pub paused: bool,
    pub stopped: bool,
}

type WorkflowRegistry = Mutex<BTreeMap<String, (String, Arc<WorkflowControl>)>>;

fn active_registry() -> &'static WorkflowRegistry {
    static REGISTRY: OnceLock<WorkflowRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub fn active_workflows() -> Vec<ActiveWorkflow> {
    active_registry()
        .lock()
        .map(|registry| {
            registry
                .iter()
                .map(|(id, (name, control))| ActiveWorkflow {
                    id: id.clone(),
                    name: name.clone(),
                    paused: control.paused.load(Ordering::SeqCst),
                    stopped: control.stopped.load(Ordering::SeqCst),
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn pause_workflow(id: &str) -> bool {
    set_paused(id, true)
}

pub fn resume_workflow(id: &str) -> bool {
    set_paused(id, false)
}

fn set_paused(id: &str, paused: bool) -> bool {
    active_registry()
        .lock()
        .ok()
        .and_then(|registry| registry.get(id).map(|(_, control)| control.clone()))
        .map(|control| {
            control.paused.store(paused, Ordering::SeqCst);
            true
        })
        .unwrap_or(false)
}

pub fn stop_workflow(id: &str) -> bool {
    active_registry()
        .lock()
        .ok()
        .and_then(|registry| registry.get(id).map(|(_, control)| control.clone()))
        .map(|control| {
            control.stopped.store(true, Ordering::SeqCst);
            control.paused.store(false, Ordering::SeqCst);
            true
        })
        .unwrap_or(false)
}

struct ControlGuard {
    id: String,
}

impl Drop for ControlGuard {
    fn drop(&mut self) {
        if let Ok(mut registry) = active_registry().lock() {
            registry.remove(&self.id);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepReport {
    pub name: String,
    pub phase: String,
    pub status: StepStatus,
    pub summary: String,
    pub error: Option<String>,
    pub steps: usize,
    pub tool_calls: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhaseReport {
    pub name: String,
    pub steps: usize,
    pub completed: usize,
    pub failed: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowReport {
    pub run_id: String,
    pub name: String,
    pub description: String,
    pub status: String,
    pub agent_budget: usize,
    pub agents_started: usize,
    pub max_parallel: usize,
    pub phases: Vec<PhaseReport>,
    pub steps: Vec<StepReport>,
}

impl WorkflowReport {
    pub fn is_success(&self) -> bool {
        self.steps
            .iter()
            .all(|step| step.status == StepStatus::Completed)
    }

    pub fn render(&self) -> String {
        let mut output = format!(
            "Workflow: {} · {} · agents {}/{} · parallel {}\n",
            self.name, self.status, self.agents_started, self.agent_budget, self.max_parallel
        );
        if !self.description.is_empty() {
            output.push_str(&format!("{}\n", self.description));
        }
        for phase in &self.phases {
            output.push_str(&format!(
                "phase {}: {} step(s), {} completed, {} failed, {} skipped\n",
                phase.name, phase.steps, phase.completed, phase.failed, phase.skipped
            ));
        }
        for step in &self.steps {
            output.push_str(&format!(
                "[{}] {}{} ({} steps, {} tool calls)\n",
                match step.status {
                    StepStatus::Pending => " ",
                    StepStatus::Running => ">",
                    StepStatus::Completed => "+",
                    StepStatus::Failed => "!",
                    StepStatus::Skipped => "-",
                },
                if step.phase.is_empty() || step.phase == "default" {
                    String::new()
                } else {
                    format!("{}: ", step.phase)
                },
                step.name,
                step.steps,
                step.tool_calls
            ));
            if !step.summary.trim().is_empty() {
                for line in step.summary.lines() {
                    output.push_str(&format!("    {line}\n"));
                }
            }
            if let Some(error) = &step.error {
                output.push_str(&format!("    error: {error}\n"));
            }
        }
        output
    }
}

pub fn load(path: &Path) -> Result<Workflow> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read workflow {}", path.display()))?;
    let workflow: Workflow =
        toml::from_str(&text).with_context(|| format!("invalid workflow {}", path.display()))?;
    validate(&workflow)?;
    Ok(workflow)
}

pub fn validate(workflow: &Workflow) -> Result<()> {
    if workflow.name.trim().is_empty() {
        bail!("workflow.name must not be empty");
    }
    if workflow.steps.is_empty() {
        bail!("workflow must declare at least one [[steps]] entry");
    }
    if workflow.agent_budget == 0 {
        bail!("workflow.agent_budget must be at least 1");
    }
    if workflow.max_parallel == 0 || workflow.max_parallel > 32 {
        bail!("workflow.max_parallel must be between 1 and 32");
    }
    let mut names = BTreeSet::new();
    for step in &workflow.steps {
        if step.name.trim().is_empty() {
            bail!("workflow step name must not be empty");
        }
        if !names.insert(step.name.clone()) {
            bail!("duplicate workflow step '{}'", step.name);
        }
        if step.prompt.trim().is_empty() {
            bail!("workflow step '{}' has an empty prompt", step.name);
        }
    }
    for step in &workflow.steps {
        for dependency in &step.depends_on {
            if !names.contains(dependency) {
                bail!(
                    "workflow step '{}' depends on unknown step '{}'",
                    step.name,
                    dependency
                );
            }
        }
    }
    // Cycle check via Kahn's algorithm.
    let mut indegree: BTreeMap<&str, usize> = workflow
        .steps
        .iter()
        .map(|step| (step.name.as_str(), step.depends_on.len()))
        .collect();
    let mut ready: Vec<&str> = indegree
        .iter()
        .filter_map(|(name, degree)| (*degree == 0).then_some(*name))
        .collect();
    let mut visited = 0;
    while let Some(name) = ready.pop() {
        visited += 1;
        for step in &workflow.steps {
            if step.depends_on.iter().any(|dependency| dependency == name)
                && let Some(degree) = indegree.get_mut(step.name.as_str())
            {
                *degree = degree.saturating_sub(1);
                if *degree == 0 {
                    ready.push(step.name.as_str());
                }
            }
        }
    }
    if visited != workflow.steps.len() {
        bail!("workflow contains a dependency cycle");
    }
    Ok(())
}

pub async fn run_path(
    path: &Path,
    provider: Arc<dyn Provider>,
    model: String,
    effort: Option<String>,
    config: Config,
    ctx: crate::tools::ToolContext,
) -> Result<WorkflowReport> {
    let workflow = load(path)?;
    let store = crate::state::StateStore::open().ok();
    run_with_store(workflow, provider, model, effort, config, ctx, store).await
}

pub async fn run(
    workflow: Workflow,
    provider: Arc<dyn Provider>,
    model: String,
    effort: Option<String>,
    config: Config,
    ctx: crate::tools::ToolContext,
) -> Result<WorkflowReport> {
    run_with_store(workflow, provider, model, effort, config, ctx, None).await
}

pub async fn run_with_store(
    workflow: Workflow,
    provider: Arc<dyn Provider>,
    model: String,
    effort: Option<String>,
    config: Config,
    ctx: crate::tools::ToolContext,
    store: Option<crate::state::StateStore>,
) -> Result<WorkflowReport> {
    validate(&workflow)?;
    let registry = ToolRegistry::for_config_at(&config, &ctx.cwd);
    let runner = SessionSubagentRunner::new(
        provider,
        model,
        effort,
        registry,
        ctx,
        Arc::new(config),
        EventBus::default(),
        1,
        false,
        Vec::new(),
    );

    let run_id = uuid::Uuid::new_v4().to_string();
    let started_at = crate::state::now_epoch();
    let control = Arc::new(WorkflowControl::default());
    if let Ok(mut registry) = active_registry().lock() {
        registry.insert(
            run_id.clone(),
            (workflow.name.clone(), Arc::clone(&control)),
        );
    }
    let _control_guard = ControlGuard { id: run_id.clone() };
    let phase_order = phase_order(&workflow);
    let step_order: BTreeMap<&str, usize> = workflow
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| (step.name.as_str(), index))
        .collect();
    let mut statuses: BTreeMap<String, StepStatus> = workflow
        .steps
        .iter()
        .map(|step| (step.name.clone(), StepStatus::Pending))
        .collect();
    let mut summaries: BTreeMap<String, String> = BTreeMap::new();
    let mut reports: BTreeMap<String, StepReport> = BTreeMap::new();
    let mut agents_started = 0usize;
    let mut status = "running";

    loop {
        if control.stopped.load(Ordering::SeqCst) {
            status = "stopped";
            skip_pending(&workflow, &mut statuses, &mut reports, "workflow stopped");
            break;
        }
        if control.paused.load(Ordering::SeqCst) {
            status = "paused";
            let snapshot = build_report(
                &workflow,
                &run_id,
                status,
                &phase_order,
                agents_started,
                &reports,
            );
            persist_run(&store, &snapshot, started_at);
            while control.paused.load(Ordering::SeqCst) && !control.stopped.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            if control.stopped.load(Ordering::SeqCst) {
                status = "stopped";
                skip_pending(&workflow, &mut statuses, &mut reports, "workflow stopped");
                break;
            }
            status = "running";
        }
        let ready: Vec<WorkflowStep> = workflow
            .steps
            .iter()
            .filter(|step| statuses.get(&step.name).copied() == Some(StepStatus::Pending))
            .filter(|step| {
                step.depends_on.iter().all(|dependency| {
                    statuses.get(dependency).copied() == Some(StepStatus::Completed)
                })
            })
            .cloned()
            .collect();
        let blocked: Vec<WorkflowStep> = workflow
            .steps
            .iter()
            .filter(|step| statuses.get(&step.name).copied() == Some(StepStatus::Pending))
            .filter(|step| {
                step.depends_on.iter().any(|dependency| {
                    matches!(
                        statuses.get(dependency).copied(),
                        Some(StepStatus::Failed) | Some(StepStatus::Skipped)
                    )
                })
            })
            .cloned()
            .collect();
        if ready.is_empty() && blocked.is_empty() {
            break;
        }
        for step in blocked {
            let phase = phase_name(&step);
            statuses.insert(step.name.clone(), StepStatus::Skipped);
            reports.insert(
                step.name.clone(),
                StepReport {
                    name: step.name,
                    phase,
                    status: StepStatus::Skipped,
                    summary: String::new(),
                    error: Some("dependency did not complete".to_string()),
                    steps: 0,
                    tool_calls: 0,
                },
            );
        }
        if ready.is_empty() {
            continue;
        }

        if agents_started >= workflow.agent_budget {
            status = "budget_exhausted";
            let pending: Vec<WorkflowStep> = workflow
                .steps
                .iter()
                .filter(|step| statuses.get(&step.name).copied() == Some(StepStatus::Pending))
                .cloned()
                .collect();
            for step in pending {
                statuses.insert(step.name.clone(), StepStatus::Skipped);
                reports.insert(
                    step.name.clone(),
                    StepReport {
                        name: step.name.clone(),
                        phase: phase_name(&step),
                        status: StepStatus::Skipped,
                        summary: String::new(),
                        error: Some("agent budget exhausted".to_string()),
                        steps: 0,
                        tool_calls: 0,
                    },
                );
            }
            break;
        }

        let mut ready = ready;
        ready.sort_by_key(|step| {
            (
                phase_order
                    .iter()
                    .position(|phase| phase == &phase_name(step))
                    .unwrap_or(usize::MAX),
                step_order
                    .get(step.name.as_str())
                    .copied()
                    .unwrap_or(usize::MAX),
            )
        });
        let first_phase = ready.first().map(phase_name).unwrap_or_default();
        ready.retain(|step| phase_name(step) == first_phase);
        let remaining = workflow.agent_budget.saturating_sub(agents_started);
        ready.truncate(remaining.min(workflow.max_parallel));

        for step in &ready {
            statuses.insert(step.name.clone(), StepStatus::Running);
        }
        agents_started += ready.len();
        let futures = ready.iter().map(|step| {
            let prompt = dependency_context(step, &summaries);
            let request = SubagentRequest {
                description: step.name.clone(),
                prompt,
                agent: step.agent.clone(),
                model: step.model.clone(),
                allowed_tools: step.tools.clone(),
                worktree: step.worktree,
                ..SubagentRequest::default()
            };
            let runner = &runner;
            async move { (step.name.clone(), runner.run(request).await) }
        });
        let results = futures_util::future::join_all(futures).await;
        for (name, result) in results {
            let phase = workflow
                .steps
                .iter()
                .find(|step| step.name == name.as_str())
                .map(phase_name)
                .unwrap_or_else(|| "default".to_string());
            match result {
                Ok(output) => {
                    statuses.insert(name.clone(), StepStatus::Completed);
                    summaries.insert(name.clone(), output.summary.clone());
                    reports.insert(
                        name.clone(),
                        StepReport {
                            name,
                            phase,
                            status: StepStatus::Completed,
                            summary: output.summary,
                            error: None,
                            steps: output.steps,
                            tool_calls: output.tool_calls,
                        },
                    );
                }
                Err(err) => {
                    statuses.insert(name.clone(), StepStatus::Failed);
                    reports.insert(
                        name.clone(),
                        StepReport {
                            name,
                            phase,
                            status: StepStatus::Failed,
                            summary: String::new(),
                            error: Some(format!("{err:#}")),
                            steps: 0,
                            tool_calls: 0,
                        },
                    );
                }
            }
        }
        let snapshot = build_report(
            &workflow,
            &run_id,
            status,
            &phase_order,
            agents_started,
            &reports,
        );
        persist_run(&store, &snapshot, started_at);
    }

    let steps = workflow
        .steps
        .iter()
        .map(|step| {
            reports.remove(&step.name).unwrap_or(StepReport {
                name: step.name.clone(),
                phase: phase_name(step),
                status: StepStatus::Skipped,
                summary: String::new(),
                error: Some("step did not run".to_string()),
                steps: 0,
                tool_calls: 0,
            })
        })
        .collect::<Vec<_>>();
    if status == "running" {
        status = if steps
            .iter()
            .all(|step| step.status == StepStatus::Completed)
        {
            "completed"
        } else {
            "failed"
        };
    }
    let report = WorkflowReport {
        run_id: run_id.clone(),
        name: workflow.name,
        description: workflow.description,
        status: status.to_string(),
        agent_budget: workflow.agent_budget,
        agents_started,
        max_parallel: workflow.max_parallel,
        phases: phase_reports(&phase_order, &steps),
        steps,
    };
    persist_run(&store, &report, started_at);
    Ok(report)
}

fn skip_pending(
    workflow: &Workflow,
    statuses: &mut BTreeMap<String, StepStatus>,
    reports: &mut BTreeMap<String, StepReport>,
    reason: &str,
) {
    for step in &workflow.steps {
        if statuses.get(&step.name).copied() == Some(StepStatus::Pending) {
            statuses.insert(step.name.clone(), StepStatus::Skipped);
            reports.insert(
                step.name.clone(),
                StepReport {
                    name: step.name.clone(),
                    phase: phase_name(step),
                    status: StepStatus::Skipped,
                    summary: String::new(),
                    error: Some(reason.to_string()),
                    steps: 0,
                    tool_calls: 0,
                },
            );
        }
    }
}

fn build_report(
    workflow: &Workflow,
    run_id: &str,
    status: &str,
    phase_order: &[String],
    agents_started: usize,
    reports: &BTreeMap<String, StepReport>,
) -> WorkflowReport {
    let steps = workflow
        .steps
        .iter()
        .map(|step| {
            reports.get(&step.name).cloned().unwrap_or(StepReport {
                name: step.name.clone(),
                phase: phase_name(step),
                status: StepStatus::Pending,
                summary: String::new(),
                error: None,
                steps: 0,
                tool_calls: 0,
            })
        })
        .collect::<Vec<_>>();
    WorkflowReport {
        run_id: run_id.to_string(),
        name: workflow.name.clone(),
        description: workflow.description.clone(),
        status: status.to_string(),
        agent_budget: workflow.agent_budget,
        agents_started,
        max_parallel: workflow.max_parallel,
        phases: phase_reports(phase_order, &steps),
        steps,
    }
}

fn persist_run(store: &Option<crate::state::StateStore>, report: &WorkflowReport, started_at: i64) {
    let Some(store) = store else {
        return;
    };
    let record = crate::state::WorkflowRunRecord {
        id: report.run_id.clone(),
        name: report.name.clone(),
        status: report.status.clone(),
        agents_started: report.agents_started,
        agent_budget: report.agent_budget,
        started_at,
        updated_at: crate::state::now_epoch(),
        report_json: serde_json::to_string(report).unwrap_or_else(|_| "{}".to_string()),
    };
    let _ = store.save_workflow_run(&record);
}

fn phase_name(step: &WorkflowStep) -> String {
    let phase = step.phase.trim();
    if phase.is_empty() {
        "default".to_string()
    } else {
        phase.to_string()
    }
}

fn phase_order(workflow: &Workflow) -> Vec<String> {
    let mut phases = Vec::new();
    for step in &workflow.steps {
        let phase = phase_name(step);
        if !phases.contains(&phase) {
            phases.push(phase);
        }
    }
    phases
}

fn phase_reports(phase_order: &[String], steps: &[StepReport]) -> Vec<PhaseReport> {
    phase_order
        .iter()
        .map(|phase| {
            let selected: Vec<&StepReport> =
                steps.iter().filter(|step| &step.phase == phase).collect();
            PhaseReport {
                name: phase.clone(),
                steps: selected.len(),
                completed: selected
                    .iter()
                    .filter(|step| step.status == StepStatus::Completed)
                    .count(),
                failed: selected
                    .iter()
                    .filter(|step| step.status == StepStatus::Failed)
                    .count(),
                skipped: selected
                    .iter()
                    .filter(|step| step.status == StepStatus::Skipped)
                    .count(),
            }
        })
        .collect()
}

fn dependency_context(step: &WorkflowStep, summaries: &BTreeMap<String, String>) -> String {
    let mut prompt = step.prompt.clone();
    if step.depends_on.is_empty() {
        return prompt;
    }
    prompt.push_str("\n\nCompleted dependency results:\n");
    for dependency in &step.depends_on {
        if let Some(summary) = summaries.get(dependency) {
            prompt.push_str(&format!("\n## {dependency}\n{summary}\n"));
        }
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::types::ProviderStream;
    use crate::provider::{ChatRequest, ChatResponse, StreamEvent};
    use crate::tools::ToolContext;
    use async_trait::async_trait;
    use tempfile::tempdir;

    struct EchoProvider;

    #[async_trait]
    impl Provider for EchoProvider {
        fn name(&self) -> &str {
            "echo"
        }
        fn base_url(&self) -> &str {
            "http://localhost"
        }
        async fn chat_stream(&self, request: ChatRequest) -> Result<ProviderStream> {
            let prompt = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == crate::provider::types::Role::User)
                .and_then(|message| message.content.as_deref())
                .unwrap_or("");
            let response = ChatResponse {
                content: format!("done: {prompt}"),
                ..ChatResponse::default()
            };
            let (tx, stream) = ProviderStream::channel(4);
            tx.send(Ok(StreamEvent::Finished(response))).await.unwrap();
            drop(tx);
            Ok(stream)
        }
        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec!["echo".to_string()])
        }
    }

    fn ctx(dir: &Path) -> ToolContext {
        let config = Config::default();
        ToolContext::from_config(dir, &config.tools).unwrap()
    }

    #[test]
    fn validates_cycles_and_unknown_dependencies() {
        let mut workflow = Workflow {
            name: "bad".to_string(),
            description: String::new(),
            agent_budget: 8,
            max_parallel: 2,
            steps: vec![WorkflowStep {
                name: "a".to_string(),
                description: String::new(),
                prompt: "a".to_string(),
                depends_on: vec!["b".to_string()],
                agent: None,
                model: None,
                tools: Vec::new(),
                worktree: false,
                phase: "build".to_string(),
            }],
        };
        assert!(validate(&workflow).is_err());
        workflow.steps[0].depends_on = vec!["a".to_string()];
        assert!(validate(&workflow).is_err());
    }

    #[tokio::test]
    async fn enforces_agent_budget_and_reports_skipped_steps() {
        let dir = tempdir().unwrap();
        let workflow = Workflow {
            name: "budget".to_string(),
            description: String::new(),
            agent_budget: 1,
            max_parallel: 4,
            steps: (1..=3)
                .map(|index| WorkflowStep {
                    name: format!("step-{index}"),
                    description: String::new(),
                    prompt: format!("work {index}"),
                    depends_on: Vec::new(),
                    agent: None,
                    model: None,
                    tools: Vec::new(),
                    worktree: false,
                    phase: "build".to_string(),
                })
                .collect(),
        };
        let report = run(
            workflow,
            Arc::new(EchoProvider),
            "echo".to_string(),
            None,
            Config::default(),
            ctx(dir.path()),
        )
        .await
        .unwrap();
        assert_eq!(report.status, "budget_exhausted");
        assert_eq!(report.agents_started, 1);
        assert_eq!(
            report
                .steps
                .iter()
                .filter(|step| step.status == StepStatus::Completed)
                .count(),
            1
        );
        assert_eq!(
            report
                .steps
                .iter()
                .filter(|step| step.status == StepStatus::Skipped)
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn persists_workflow_run_state_and_phases() {
        let dir = tempdir().unwrap();
        let store = crate::state::StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let workflow = Workflow {
            name: "phased".to_string(),
            description: String::new(),
            agent_budget: 8,
            max_parallel: 2,
            steps: vec![
                WorkflowStep {
                    name: "research".to_string(),
                    description: String::new(),
                    prompt: "research".to_string(),
                    depends_on: Vec::new(),
                    agent: None,
                    model: None,
                    tools: Vec::new(),
                    worktree: false,
                    phase: "explore".to_string(),
                },
                WorkflowStep {
                    name: "implement".to_string(),
                    description: String::new(),
                    prompt: "implement".to_string(),
                    depends_on: vec!["research".to_string()],
                    agent: None,
                    model: None,
                    tools: Vec::new(),
                    worktree: false,
                    phase: "build".to_string(),
                },
            ],
        };
        let report = run_with_store(
            workflow,
            Arc::new(EchoProvider),
            "echo".to_string(),
            None,
            Config::default(),
            ctx(dir.path()),
            Some(store.clone()),
        )
        .await
        .unwrap();
        assert_eq!(report.status, "completed");
        assert_eq!(
            report
                .phases
                .iter()
                .map(|phase| phase.name.as_str())
                .collect::<Vec<_>>(),
            vec!["explore", "build"]
        );
        let runs = store.list_workflow_runs(10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].name, "phased");
        assert_eq!(runs[0].status, "completed");
        assert!(runs[0].report_json.contains("research"));
    }

    struct SlowProvider {
        active: Arc<std::sync::atomic::AtomicUsize>,
        max_active: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Provider for SlowProvider {
        fn name(&self) -> &str {
            "slow"
        }
        fn base_url(&self) -> &str {
            "http://localhost"
        }
        async fn chat_stream(&self, request: ChatRequest) -> Result<ProviderStream> {
            use std::sync::atomic::Ordering;
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            let prompt = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == crate::provider::types::Role::User)
                .and_then(|message| message.content.as_deref())
                .unwrap_or("");
            let response = ChatResponse {
                content: format!("done: {prompt}"),
                ..ChatResponse::default()
            };
            let (tx, stream) = ProviderStream::channel(4);
            tx.send(Ok(StreamEvent::Finished(response))).await.unwrap();
            drop(tx);
            Ok(stream)
        }
        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec!["slow".to_string()])
        }
    }

    #[tokio::test]
    async fn max_parallel_limits_concurrent_agents() {
        let dir = tempdir().unwrap();
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let workflow = Workflow {
            name: "parallel".to_string(),
            description: String::new(),
            agent_budget: 8,
            max_parallel: 2,
            steps: (1..=4)
                .map(|index| WorkflowStep {
                    name: format!("step-{index}"),
                    description: String::new(),
                    prompt: format!("work {index}"),
                    depends_on: Vec::new(),
                    agent: None,
                    model: None,
                    tools: Vec::new(),
                    worktree: false,
                    phase: "build".to_string(),
                })
                .collect(),
        };
        let report = run(
            workflow,
            Arc::new(SlowProvider {
                active: Arc::clone(&active),
                max_active: Arc::clone(&max_active),
            }),
            "slow".to_string(),
            None,
            Config::default(),
            ctx(dir.path()),
        )
        .await
        .unwrap();
        assert!(report.is_success());
        assert!(
            max_active.load(std::sync::atomic::Ordering::SeqCst) <= 2,
            "max concurrency exceeded: {}",
            max_active.load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn workflow_can_be_paused_resumed_and_stopped() {
        let dir = tempdir().unwrap();
        let workflow = Workflow {
            name: "control-test".to_string(),
            description: String::new(),
            agent_budget: 8,
            max_parallel: 1,
            steps: (1..=4)
                .map(|index| WorkflowStep {
                    name: format!("step-{index}"),
                    description: String::new(),
                    prompt: format!("work {index}"),
                    depends_on: Vec::new(),
                    agent: None,
                    model: None,
                    tools: Vec::new(),
                    worktree: false,
                    phase: "build".to_string(),
                })
                .collect(),
        };
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = tokio::spawn(run(
            workflow,
            Arc::new(SlowProvider { active, max_active }),
            "slow".to_string(),
            None,
            Config::default(),
            ctx(dir.path()),
        ));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let id = loop {
            if let Some(active) = active_workflows()
                .into_iter()
                .find(|run| run.name == "control-test")
            {
                break active.id;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "workflow did not register"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert!(pause_workflow(&id));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            active_workflows()
                .into_iter()
                .find(|run| run.id == id)
                .is_some_and(|run| run.paused)
        );
        assert!(resume_workflow(&id));
        assert!(stop_workflow(&id));
        let report = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("workflow did not stop")
            .expect("workflow task panicked")
            .expect("workflow failed");
        assert_eq!(report.status, "stopped");
        assert!(
            report
                .steps
                .iter()
                .any(|step| step.status == StepStatus::Skipped)
        );
    }

    #[tokio::test]
    async fn runs_dependencies_and_passes_summaries() {
        let dir = tempdir().unwrap();
        let workflow = Workflow {
            name: "review".to_string(),
            description: "deps".to_string(),
            agent_budget: 8,
            max_parallel: 2,
            steps: vec![
                WorkflowStep {
                    name: "inspect".to_string(),
                    description: String::new(),
                    prompt: "inspect the code".to_string(),
                    depends_on: Vec::new(),
                    agent: None,
                    model: None,
                    tools: Vec::new(),
                    worktree: false,
                    phase: "research".to_string(),
                },
                WorkflowStep {
                    name: "verify".to_string(),
                    description: String::new(),
                    prompt: "verify the findings".to_string(),
                    depends_on: vec!["inspect".to_string()],
                    agent: None,
                    model: None,
                    tools: Vec::new(),
                    worktree: false,
                    phase: "verify".to_string(),
                },
            ],
        };
        let report = run(
            workflow,
            Arc::new(EchoProvider),
            "echo".to_string(),
            None,
            Config::default(),
            ctx(dir.path()),
        )
        .await
        .unwrap();
        assert!(report.is_success());
        assert_eq!(report.steps[0].status, StepStatus::Completed);
        assert_eq!(report.steps[1].status, StepStatus::Completed);
        assert!(report.steps[1].summary.contains("done: inspect the code"));
    }
}
