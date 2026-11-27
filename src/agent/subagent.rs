//! Provider-backed runner for delegated agents.
//!
//! Supports named agent definitions, per-agent tool allowlists, model
//! overrides, background execution, continuation from a persisted sidechain,
//! and throwaway git worktrees.

use super::AgentSession;
use super::worktree::Worktree;
use crate::config::{Config, HookEvent};
use crate::event::{Event, EventBus, SubagentState};
use crate::provider::{Message, Provider};
use crate::tools::task::{SubagentOutput, SubagentRequest, SubagentRunner};
use crate::tools::{ToolContext, ToolRegistry};
use crate::util::text::one_line;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const MAX_SUBAGENT_DEPTH: usize = 2;
const MAX_SUBAGENT_STEPS: usize = 32;

#[derive(Default)]
struct Shared {
    sequence: AtomicU64,
    notifications: Mutex<Vec<String>>,
    transcripts: Mutex<HashMap<String, PathBuf>>,
}

pub struct SessionSubagentRunner {
    provider: Arc<dyn Provider>,
    model: String,
    effort: Option<String>,
    registry: ToolRegistry,
    ctx: ToolContext,
    config: Arc<Config>,
    bus: EventBus,
    depth: usize,
    session_id: String,
    shared: Arc<Shared>,
}

impl Clone for SessionSubagentRunner {
    fn clone(&self) -> Self {
        Self {
            provider: Arc::clone(&self.provider),
            model: self.model.clone(),
            effort: self.effort.clone(),
            registry: self.registry.clone(),
            ctx: self.ctx.clone(),
            config: Arc::clone(&self.config),
            bus: self.bus.clone(),
            depth: self.depth,
            session_id: self.session_id.clone(),
            shared: Arc::clone(&self.shared),
        }
    }
}

impl SessionSubagentRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn Provider>,
        model: String,
        effort: Option<String>,
        registry: ToolRegistry,
        ctx: ToolContext,
        config: Arc<Config>,
        bus: EventBus,
        depth: usize,
    ) -> Self {
        let session_id = ctx.session_id.clone();
        Self {
            provider,
            model,
            effort,
            registry,
            ctx,
            config,
            bus,
            depth,
            session_id,
            shared: Arc::new(Shared::default()),
        }
    }

    fn next_id(&self) -> String {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        format!(
            "agent_{}_{}_{}",
            std::process::id(),
            stamp,
            self.shared.sequence.fetch_add(1, Ordering::Relaxed) + 1
        )
    }

    async fn execute(
        &self,
        request: &SubagentRequest,
        id: String,
        initial: Option<(String, Vec<Message>)>,
    ) -> Result<SubagentOutput> {
        if self.depth > MAX_SUBAGENT_DEPTH {
            bail!("subagent recursion limit reached");
        }
        let description = if request.description.trim().is_empty() {
            initial
                .as_ref()
                .map(|(description, _)| description.clone())
                .unwrap_or_else(|| request.prompt.chars().take(48).collect())
        } else {
            request.description.clone()
        };
        let definition = request.agent.as_ref().and_then(|name| {
            self.ctx
                .agents
                .lock()
                .ok()
                .and_then(|agents| agents.get(name).cloned())
        });
        if request.agent.is_some() && definition.is_none() {
            bail!(
                "unknown agent definition '{}'",
                request.agent.as_deref().unwrap_or("")
            );
        }
        if let Some(agent) = &definition
            && agent.mode == crate::agents::AgentMode::Primary
        {
            bail!(
                "'{}' is a primary agent; switch to it with /agent or --agent instead of delegating",
                agent.name
            );
        }
        let model = request
            .model
            .clone()
            .or_else(|| definition.as_ref().and_then(|agent| agent.model.clone()))
            .unwrap_or_else(|| self.model.clone());

        let tools = if !request.allowed_tools.is_empty() {
            self.registry.subset(&request.allowed_tools)
        } else if let Some(definition) = &definition {
            if definition.tools.is_empty() {
                self.registry.for_subagent()
            } else {
                self.registry.subset(&definition.tools)
            }
        } else {
            self.registry.for_subagent()
        };
        if tools.names().is_empty() {
            bail!(
                "agent '{}' resolves to an empty tool allowlist",
                description
            );
        }

        let mut ctx = self.ctx.clone();
        let _worktree = if request.worktree {
            Some(Worktree::create(&ctx.cwd, &description)?)
        } else {
            None
        };
        if let Some(worktree) = &_worktree {
            ctx = ctx.relocate(worktree.path())?;
        }
        let hooks = crate::agent::build_hook_engine(&self.config, &ctx.cwd, &ctx.shell);
        let start = hooks
            .run(
                HookEvent::SubagentStart,
                Some(&description),
                serde_json::json!({
                    "id": id,
                    "description": description,
                    "agent": request.agent,
                    "prompt": request.prompt,
                    "worktree": request.worktree,
                }),
            )
            .await;
        if start.blocked {
            bail!(
                "blocked by SubagentStart hook: {}",
                start
                    .reason
                    .unwrap_or_else(|| "no reason given".to_string())
            );
        }
        self.bus.publish(Event::Subagent {
            description: description.clone(),
            state: SubagentState::Started,
            message: Some(id.clone()),
        });

        let mut config = (*self.config).clone();
        config.general.max_steps = config
            .general
            .max_subagent_steps
            .clamp(2, MAX_SUBAGENT_STEPS);
        let config = Arc::new(config);

        let mutating = tools.names().iter().any(|name| {
            !matches!(
                *name,
                "read_file"
                    | "read_media"
                    | "grep"
                    | "glob"
                    | "list_dir"
                    | "git_status"
                    | "git_diff"
                    | "process_output"
                    | "process_stop"
                    | "web_fetch"
                    | "web_search"
                    | "lsp_diagnostics"
                    | "skill"
            )
        });
        let system_prompt = request
            .system_prompt
            .clone()
            .or_else(|| definition.as_ref().map(|agent| agent.prompt.clone()))
            .unwrap_or_else(|| {
                if mutating {
                    format!(
                        "You are a delegated coding agent working in {}.\nComplete the assigned task using the tools available to you. Verify your work and return a concise report.",
                        ctx.cwd.display()
                    )
                } else {
                    subagent_system_prompt(&ctx.cwd)
                }
            });

        let mut session = AgentSession::new_internal(
            Arc::clone(&self.provider),
            model.clone(),
            tools,
            ctx.clone(),
            config,
            EventBus::new(64),
            self.depth + 1,
        );
        session.set_session_id(&id);
        session.set_effort(self.effort.clone());
        session.set_system_prompt(system_prompt);
        if let Some((_, messages)) = &initial
            && !messages.is_empty()
        {
            session.import_messages(messages.clone());
        }

        let mut sink = |_event| {};
        let result = session.run_turn(&request.prompt, &mut sink).await;
        let messages = session.export_messages();
        let transcript = save_transcript(
            &self.session_id,
            &id,
            &description,
            request.agent.as_deref(),
            &model,
            &messages,
        );
        if let Ok(path) = &transcript
            && let Ok(mut transcripts) = self.shared.transcripts.lock()
        {
            transcripts.insert(id.clone(), path.clone());
        }
        let transcript_path = transcript
            .as_ref()
            .ok()
            .map(|path| path.display().to_string());

        let _ = hooks
            .run(
                HookEvent::SubagentStop,
                Some(&description),
                serde_json::json!({
                    "id": id,
                    "description": description,
                    "agent": request.agent,
                    "ok": result.is_ok(),
                }),
            )
            .await;
        if let Ok(path) = &transcript {
            self.bus.publish(Event::SubagentTranscript {
                description: description.clone(),
                lines: lines_for(&messages),
                path: Some(path.display().to_string()),
            });
        }

        match result {
            Ok(turn) => {
                let summary = if turn.text.trim().is_empty() {
                    "(no final answer)".to_string()
                } else {
                    turn.text.trim().to_string()
                };
                self.bus.publish(Event::Subagent {
                    description,
                    state: SubagentState::Finished,
                    message: Some(one_line(&summary, 240)),
                });
                Ok(SubagentOutput {
                    summary,
                    steps: turn.steps,
                    tool_calls: turn.tool_calls,
                    id,
                    background: false,
                    transcript_path,
                })
            }
            Err(err) => {
                self.bus.publish(Event::Subagent {
                    description,
                    state: SubagentState::Failed,
                    message: Some(one_line(&format!("{err:#}"), 240)),
                });
                Err(err)
            }
        }
    }

    fn spawn_background(&self, request: SubagentRequest, id: String) {
        let runner = self.clone();
        let shared = Arc::clone(&self.shared);
        let description = request.description.clone();
        tokio::spawn(async move {
            let result = runner.execute(&request, id.clone(), None).await;
            match &result {
                Ok(output) => {
                    if let Ok(mut notifications) = shared.notifications.lock() {
                        notifications.push(format!(
                            "background agent '{description}' ({id}) finished: {}",
                            one_line(&output.summary, 300)
                        ));
                    }
                }
                Err(err) => {
                    if let Ok(mut notifications) = shared.notifications.lock() {
                        notifications.push(format!(
                            "background agent '{description}' ({id}) failed: {err:#}"
                        ));
                    }
                }
            }
        });
    }
}

#[async_trait]
impl SubagentRunner for SessionSubagentRunner {
    async fn run(&self, request: SubagentRequest) -> Result<SubagentOutput> {
        if let Some(id) = &request.continue_from {
            return self.continue_agent(id, &request.prompt).await;
        }
        let id = self.next_id();
        if request.background {
            self.spawn_background(request.clone(), id.clone());
            return Ok(SubagentOutput {
                summary: "started".to_string(),
                id,
                background: true,
                ..SubagentOutput::default()
            });
        }
        self.execute(&request, id, None).await
    }

    fn take_notifications(&self) -> Vec<String> {
        self.shared
            .notifications
            .lock()
            .map(|mut notifications| std::mem::take(&mut *notifications))
            .unwrap_or_default()
    }

    async fn continue_agent(&self, id: &str, prompt: &str) -> Result<SubagentOutput> {
        let file = load_transcript(&self.session_id, id)?;
        let request = SubagentRequest {
            description: file.description.clone(),
            prompt: prompt.to_string(),
            agent: file.agent.clone(),
            model: Some(file.model.clone()),
            ..Default::default()
        };
        self.execute(
            &request,
            id.to_string(),
            Some((file.description, file.messages)),
        )
        .await
    }

    fn transcript(&self, id: &str) -> Option<Vec<String>> {
        load_transcript(&self.session_id, id)
            .ok()
            .map(|file| lines_for(&file.messages))
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TranscriptFile {
    id: String,
    description: String,
    agent: Option<String>,
    model: String,
    updated: i64,
    messages: Vec<Message>,
}

fn transcript_dir(session_id: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_AGENT_TRANSCRIPTS") {
        return Some(PathBuf::from(path).join(session_id));
    }
    let base = dirs::data_local_dir()?;
    Some(
        base.join(crate::config::APP_NAME)
            .join("agents")
            .join(session_id),
    )
}

fn save_transcript(
    session_id: &str,
    id: &str,
    description: &str,
    agent: Option<&str>,
    model: &str,
    messages: &[Message],
) -> Result<PathBuf> {
    let dir = transcript_dir(session_id).context("cannot determine transcript directory")?;
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{id}.json"));
    let redacted: Vec<Message> = messages
        .iter()
        .map(|message| {
            let mut message = message.clone();
            message.content = message.content.as_deref().map(crate::redact::redact);
            message
        })
        .collect();
    let file = TranscriptFile {
        id: id.to_string(),
        description: description.to_string(),
        agent: agent.map(str::to_string),
        model: model.to_string(),
        updated: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0),
        messages: redacted,
    };
    std::fs::write(&path, serde_json::to_vec_pretty(&file)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

fn load_transcript(session_id: &str, id: &str) -> Result<TranscriptFile> {
    let dir = transcript_dir(session_id).context("cannot determine transcript directory")?;
    let path = dir.join(format!("{id}.json"));
    let data = std::fs::read(&path)
        .with_context(|| format!("cannot read agent transcript {}", path.display()))?;
    serde_json::from_slice(&data)
        .with_context(|| format!("invalid agent transcript {}", path.display()))
}

fn lines_for(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| {
            let role = message.role.as_str();
            let content = message.content.as_deref()?.trim();
            if content.is_empty() {
                None
            } else {
                Some(format!("{role}: {}", one_line(content, 400)))
            }
        })
        .collect()
}

fn subagent_system_prompt(cwd: &Path) -> String {
    format!(
        "You are a read-only research subagent working in {cwd}.\n\
         Use read_file, grep, glob, list_dir, git_status and git_diff to investigate.\n\
         You cannot modify files or run shell commands. Never claim to have changed anything.\n\
         Return a concise report with concrete file paths and line numbers.\n\
         If you cannot answer, state exactly what is missing.",
        cwd = cwd.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ToolsConfig};
    use crate::provider::types::{ProviderStream, Role};
    use crate::provider::{ChatRequest, ChatResponse, StreamEvent};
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
            let text = request
                .messages
                .iter()
                .filter(|message| message.role == Role::User)
                .filter_map(|message| message.content.as_deref())
                .collect::<Vec<_>>()
                .join("|");
            let (tx, stream) = ProviderStream::channel(4);
            tx.send(Ok(StreamEvent::Finished(ChatResponse {
                content: text,
                ..ChatResponse::default()
            })))
            .await
            .unwrap();
            drop(tx);
            Ok(stream)
        }

        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec!["echo".to_string()])
        }
    }

    fn runner(dir: &Path) -> SessionSubagentRunner {
        let config = Arc::new(Config::default());
        let ctx = ToolContext::from_config(dir, &ToolsConfig::default()).unwrap();
        SessionSubagentRunner::new(
            Arc::new(EchoProvider),
            "echo".to_string(),
            None,
            ToolRegistry::with_defaults(),
            ctx,
            config,
            EventBus::default(),
            0,
        )
    }

    #[tokio::test]
    async fn foreground_agent_runs_and_saves_a_sidechain() {
        let dir = tempdir().unwrap();
        let runner = runner(dir.path());
        let output = runner
            .run(SubagentRequest {
                description: "echo".to_string(),
                prompt: "hello".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(output.summary, "hello");
        assert!(!output.id.is_empty());
        assert!(output.transcript_path.is_some());
        let transcript = runner.transcript(&output.id).unwrap();
        assert!(transcript.iter().any(|line| line.contains("hello")));
    }

    #[tokio::test]
    async fn named_agent_uses_its_definition_and_can_continue() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/agents/reviewer.md"),
            "---\ndescription: Review changes\ntools: [read_file, grep]\nmodel: reviewed-model\n---\nYou are a strict reviewer.",
        )
        .unwrap();
        let runner = runner(dir.path());
        let first = runner
            .run(SubagentRequest {
                description: "review".to_string(),
                prompt: "first".to_string(),
                agent: Some("reviewer".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(first.summary.contains("first"));
        let continued = runner.continue_agent(&first.id, "second").await.unwrap();
        assert!(continued.summary.contains("second"));
        assert_eq!(continued.id, first.id);
        let transcript = runner.transcript(&first.id).unwrap();
        assert!(transcript.iter().any(|line| line.contains("first")));
        assert!(transcript.iter().any(|line| line.contains("second")));
    }

    #[tokio::test]
    async fn unknown_agent_is_rejected() {
        let dir = tempdir().unwrap();
        let runner = runner(dir.path());
        let error = runner
            .run(SubagentRequest {
                description: "x".to_string(),
                prompt: "x".to_string(),
                agent: Some("missing".to_string()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown agent"));
    }

    #[tokio::test]
    async fn background_agent_reports_without_blocking() {
        let dir = tempdir().unwrap();
        let runner = runner(dir.path());
        let output = runner
            .run(SubagentRequest {
                description: "background".to_string(),
                prompt: "work".to_string(),
                background: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(output.background);
        assert!(!output.id.is_empty());
        for _ in 0..100 {
            let notifications = runner.take_notifications();
            if !notifications.is_empty() {
                assert!(notifications[0].contains(&output.id));
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("background agent did not report completion");
    }
}
