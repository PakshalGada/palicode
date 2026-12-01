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
use std::sync::Arc;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Workflow {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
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
    pub status: StepStatus,
    pub summary: String,
    pub error: Option<String>,
    pub steps: usize,
    pub tool_calls: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowReport {
    pub name: String,
    pub description: String,
    pub steps: Vec<StepReport>,
}

impl WorkflowReport {
    pub fn is_success(&self) -> bool {
        self.steps
            .iter()
            .all(|step| matches!(step.status, StepStatus::Completed | StepStatus::Skipped))
    }

    pub fn render(&self) -> String {
        let mut output = format!("Workflow: {}\n", self.name);
        if !self.description.is_empty() {
            output.push_str(&format!("{}\n", self.description));
        }
        for step in &self.steps {
            output.push_str(&format!(
                "[{}] {} ({} steps, {} tool calls)\n",
                match step.status {
                    StepStatus::Pending => " ",
                    StepStatus::Running => ">",
                    StepStatus::Completed => "+",
                    StepStatus::Failed => "!",
                    StepStatus::Skipped => "-",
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
    run(workflow, provider, model, effort, config, ctx).await
}

pub async fn run(
    workflow: Workflow,
    provider: Arc<dyn Provider>,
    model: String,
    effort: Option<String>,
    config: Config,
    ctx: crate::tools::ToolContext,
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

    let mut statuses: BTreeMap<String, StepStatus> = workflow
        .steps
        .iter()
        .map(|step| (step.name.clone(), StepStatus::Pending))
        .collect();
    let mut summaries: BTreeMap<String, String> = BTreeMap::new();
    let mut reports: BTreeMap<String, StepReport> = BTreeMap::new();

    loop {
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
            statuses.insert(step.name.clone(), StepStatus::Skipped);
            reports.insert(
                step.name.clone(),
                StepReport {
                    name: step.name,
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

        for step in &ready {
            statuses.insert(step.name.clone(), StepStatus::Running);
        }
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
            match result {
                Ok(output) => {
                    statuses.insert(name.clone(), StepStatus::Completed);
                    summaries.insert(name.clone(), output.summary.clone());
                    reports.insert(
                        name.clone(),
                        StepReport {
                            name,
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
    }

    let steps = workflow
        .steps
        .iter()
        .map(|step| {
            reports.remove(&step.name).unwrap_or(StepReport {
                name: step.name.clone(),
                status: StepStatus::Skipped,
                summary: String::new(),
                error: Some("step did not run".to_string()),
                steps: 0,
                tool_calls: 0,
            })
        })
        .collect();
    Ok(WorkflowReport {
        name: workflow.name,
        description: workflow.description,
        steps,
    })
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
            steps: vec![WorkflowStep {
                name: "a".to_string(),
                description: String::new(),
                prompt: "a".to_string(),
                depends_on: vec!["b".to_string()],
                agent: None,
                model: None,
                tools: Vec::new(),
                worktree: false,
            }],
        };
        assert!(validate(&workflow).is_err());
        workflow.steps[0].depends_on = vec!["a".to_string()];
        assert!(validate(&workflow).is_err());
    }

    #[tokio::test]
    async fn runs_dependencies_and_passes_summaries() {
        let dir = tempdir().unwrap();
        let workflow = Workflow {
            name: "review".to_string(),
            description: "deps".to_string(),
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
