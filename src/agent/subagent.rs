//! Provider-backed runner for delegated agents.
//!
//! Supports named agent definitions, per-agent tool allowlists, model
//! overrides, background execution, continuation from a persisted sidechain,
//! and throwaway git worktrees.

use super::AgentEvent;
use super::AgentSession;
use super::worktree::Worktree;
use crate::config::{Config, HookEvent};
use crate::event::{Event, EventBus, SubagentState};
use crate::provider::{Message, Provider};
use crate::tools::task::{Delivery, SubagentInfo, SubagentOutput, SubagentRequest, SubagentRunner};
use crate::tools::{ToolContext, ToolRegistry};
use crate::util::text::one_line;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) const MAX_SUBAGENT_DEPTH: usize = 2;
const MAX_SUBAGENT_STEPS: usize = 32;

#[derive(Default)]
struct Shared {
    sequence: AtomicU64,
    notifications: Mutex<Vec<String>>,
    transcripts: Mutex<HashMap<String, PathBuf>>,
    handles: Mutex<HashMap<String, Arc<SubagentHandle>>>,
    step_clamp_warned: AtomicBool,
}

struct SubagentHandle {
    info: Mutex<SubagentInfo>,
    pending: Mutex<VecDeque<(String, Delivery)>>,
    interrupt: Arc<AtomicBool>,
    done: tokio::sync::Notify,
    result: Mutex<Option<SubagentOutput>>,
    error: Mutex<Option<String>>,
}

impl SubagentHandle {
    fn new(info: SubagentInfo) -> Self {
        Self {
            info: Mutex::new(info),
            pending: Mutex::new(VecDeque::new()),
            interrupt: Arc::new(AtomicBool::new(false)),
            done: tokio::sync::Notify::new(),
            result: Mutex::new(None),
            error: Mutex::new(None),
        }
    }

    fn set_status(&self, status: &str, summary: Option<String>) {
        if let Ok(mut info) = self.info.lock() {
            info.status = status.to_string();
            if summary.is_some() {
                info.summary = summary;
            }
        }
    }

    fn push(&self, message: String, delivery: Delivery) {
        if delivery == Delivery::Interject {
            self.interrupt.store(true, Ordering::SeqCst);
        }
        if let Ok(mut pending) = self.pending.lock() {
            pending.push_back((message, delivery));
        }
    }

    fn take_pending(&self) -> Option<String> {
        self.pending
            .lock()
            .ok()
            .and_then(|mut pending| pending.pop_front())
            .map(|(message, _)| message)
    }

    fn finish(&self, result: Result<SubagentOutput>) {
        match &result {
            Ok(output) => {
                self.set_status("finished", Some(output.summary.clone()));
                if let Ok(mut slot) = self.result.lock() {
                    *slot = Some(output.clone());
                }
            }
            Err(err) => {
                self.set_status("failed", Some(format!("{err:#}")));
                if let Ok(mut slot) = self.error.lock() {
                    *slot = Some(format!("{err:#}"));
                }
            }
        }
        self.done.notify_waiters();
    }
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
    /// The delegating session's edit policy, inherited by every child.
    parent_deny_edits: bool,
    parent_write_allow: Vec<String>,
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
            parent_deny_edits: self.parent_deny_edits,
            parent_write_allow: self.parent_write_allow.clone(),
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
        parent_deny_edits: bool,
        parent_write_allow: Vec<String>,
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
            parent_deny_edits,
            parent_write_allow,
            shared: Arc::new(Shared::default()),
        }
    }

    fn register_handle(
        &self,
        id: &str,
        description: &str,
        agent: Option<&str>,
        model: &str,
        worktree: Option<&Path>,
    ) -> Arc<SubagentHandle> {
        if let Ok(handles) = self.shared.handles.lock()
            && let Some(handle) = handles.get(id)
        {
            return Arc::clone(handle);
        }
        let handle = Arc::new(SubagentHandle::new(SubagentInfo {
            id: id.to_string(),
            description: description.to_string(),
            agent: agent.map(str::to_string),
            model: model.to_string(),
            status: "running".to_string(),
            summary: None,
            transcript_path: None,
            worktree: worktree.map(|path| path.display().to_string()),
        }));
        if let Ok(mut handles) = self.shared.handles.lock() {
            handles.insert(id.to_string(), Arc::clone(&handle));
        }
        handle
    }

    fn handle(&self, id: &str) -> Option<Arc<SubagentHandle>> {
        self.shared
            .handles
            .lock()
            .ok()
            .and_then(|handles| handles.get(id).cloned())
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
        // A definition may tighten or raise the recursion limit for its own
        // delegations. The spawning session sits at `self.depth`, so this
        // child is allowed when it fits under the effective limit.
        let depth_limit = definition
            .as_ref()
            .and_then(|definition| definition.max_depth)
            .unwrap_or(MAX_SUBAGENT_DEPTH);
        if self.depth + 1 > depth_limit {
            bail!(
                "subagent recursion limit reached (depth {} exceeds limit {depth_limit})",
                self.depth + 1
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

        // Resolve the child toolset once, mirroring what the permission
        // engine assumes in `authorize`: per-run allowlist, then definition,
        // then the read-only default set, then deny/capability narrowing.
        let mut tools = self
            .registry
            .resolve_subagent_tools(&request.allowed_tools, definition.as_ref());
        if let Some(definition) = &definition {
            let capability = self
                .config
                .agents
                .get(&definition.name)
                .and_then(|policy| policy.capability.as_deref())
                .and_then(crate::agents::AgentCapability::parse)
                .unwrap_or(definition.capability);
            if capability != crate::agents::AgentCapability::All {
                tools = tools.subset_names(super::capability_tools(capability));
            }
        }
        if tools.names().is_empty() {
            bail!(
                "agent '{}' resolves to an empty tool allowlist",
                description
            );
        }

        let mut ctx = self.ctx.clone();
        let mut _worktree = if request.worktree {
            Some(Worktree::create(&ctx.cwd, &description)?)
        } else {
            None
        };
        if let Some(worktree) = &mut _worktree {
            ctx = ctx.relocate(worktree.path())?;
            // Keep the tree after the child finishes so `palicode worktree
            // apply` can review and apply its diff.
            worktree.keep();
        }
        let handle = self.register_handle(
            &id,
            &description,
            request.agent.as_deref(),
            &model,
            _worktree.as_ref().map(Worktree::path),
        );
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
            id: Some(id.clone()),
            description: description.clone(),
            state: SubagentState::Started,
            message: Some(id.clone()),
        });

        let mut config = (*self.config).clone();
        let configured_steps = config.general.max_subagent_steps;
        let base_steps = if configured_steps == 0 {
            MAX_SUBAGENT_STEPS
        } else {
            configured_steps.clamp(2, MAX_SUBAGENT_STEPS)
        };
        if configured_steps != 0
            && configured_steps != base_steps
            && !self.shared.step_clamp_warned.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                configured = configured_steps,
                used = base_steps,
                "general.max_subagent_steps is clamped to {base_steps}; \
                 agent definitions may set their own max_steps"
            );
        }
        // A definition's max_steps overrides the global default and is not
        // clamped to the built-in ceiling: it is an explicit per-agent choice.
        let effective_steps = definition
            .as_ref()
            .and_then(|definition| definition.max_steps)
            .map(|steps| steps.max(2))
            .unwrap_or(base_steps);
        config.general.max_steps = effective_steps;
        if let Some(approval) = definition.as_ref().and_then(|agent| agent.approval) {
            config.general.approval_mode = approval;
        }
        let config = Arc::new(config);

        // A subagent is treated as mutating only when it actually has a tool
        // that can change the workspace; read-only research sets include
        // bookkeeping tools like todo_write and ask_user.
        let mutating = tools
            .names()
            .iter()
            .any(|name| crate::tools::is_subagent_mutation_tool(name));
        let role = if let Some(definition) = &definition {
            definition.prompt.clone()
        } else if mutating {
            format!(
                "You are a delegated coding agent working in {}.\nComplete the assigned task using the tools available to you. Verify your work and return a concise report (at most ~20 lines) with evidence.",
                ctx.cwd.display()
            )
        } else {
            subagent_system_prompt(&ctx.cwd)
        };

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
        if let Some(definition) = &definition {
            session.apply_agent_policy(&definition.name);
        }
        if let Some(prompt) = &request.system_prompt {
            // A caller-provided prompt is a full override, but it still gets
            // project context (and no agents index).
            session.set_subagent_prompt_override(prompt.clone());
        } else {
            session.set_subagent_system_prompt(&role);
        }
        // Inherit the parent's edit policy; a definition may tighten it
        // further. When the parent denies edits, its allowlist wins so a
        // plan-mode parent cannot delegate its way around the gate.
        let deny_edits =
            self.parent_deny_edits || definition.as_ref().is_some_and(|agent| agent.deny_edits);
        let write_allow = if self.parent_deny_edits {
            self.parent_write_allow.clone()
        } else {
            definition
                .as_ref()
                .map(|agent| agent.write_allow.clone())
                .unwrap_or_default()
        };
        session.set_edit_policy(deny_edits, write_allow);
        if let Some((_, messages)) = &initial
            && !messages.is_empty()
        {
            session.import_messages(messages.clone());
        }

        session.set_interrupt_token(Arc::clone(&handle.interrupt));
        // Forward the child's activity to the parent bus so the agents rail
        // shows what the subagent is doing in real time instead of only its
        // final status.
        let live_bus = self.bus.clone();
        let live_id = id.clone();
        let live_description = description.clone();
        let mut sink = move |event: AgentEvent| {
            let line = match &event {
                AgentEvent::ToolCall {
                    name, arguments, ..
                } => Some(format!("→ {} {}", name, one_line(arguments, 120))),
                AgentEvent::ToolResult {
                    name,
                    output,
                    is_error,
                    ..
                } => {
                    let mark = if *is_error { "✗" } else { "✓" };
                    Some(format!("{mark} {name}: {}", one_line(output, 160)))
                }
                AgentEvent::Status(status) => Some(one_line(status, 120)),
                _ => None,
            };
            if let Some(line) = line {
                live_bus.publish(Event::SubagentActivity {
                    id: Some(live_id.clone()),
                    description: live_description.clone(),
                    line,
                });
            }
        };
        let mut result = session.run_turn(&request.prompt, &mut sink).await;
        loop {
            let interrupted = handle.interrupt.load(Ordering::SeqCst);
            let can_continue = result.is_ok() || interrupted;
            if !can_continue {
                break;
            }
            let Some(message) = handle.take_pending() else {
                break;
            };
            handle.interrupt.store(false, Ordering::SeqCst);
            session.set_interrupt_token(Arc::clone(&handle.interrupt));
            result = session.run_turn(&message, &mut sink).await;
        }
        let messages = session.export_messages();
        let transcript = save_transcript(
            &self.session_id,
            &id,
            &description,
            request,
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
        if let Ok(mut info) = handle.info.lock() {
            info.transcript_path = transcript_path.clone();
        }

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
                id: Some(id.clone()),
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
                    id: Some(id.clone()),
                    description,
                    state: SubagentState::Finished,
                    message: Some(one_line(&summary, 240)),
                });
                let output = SubagentOutput {
                    summary,
                    steps: turn.steps,
                    tool_calls: turn.tool_calls,
                    id,
                    background: false,
                    transcript_path,
                };
                handle.finish(Ok(output.clone()));
                Ok(output)
            }
            Err(err) => {
                self.bus.publish(Event::Subagent {
                    id: Some(id.clone()),
                    description,
                    state: SubagentState::Failed,
                    message: Some(one_line(&format!("{err:#}"), 240)),
                });
                handle.finish(Err(anyhow::anyhow!("{err:#}")));
                Err(err)
            }
        }
    }

    fn spawn_background(&self, request: SubagentRequest, id: String) {
        let model = request.model.clone().unwrap_or_else(|| self.model.clone());
        let handle = self.register_handle(
            &id,
            &request.description,
            request.agent.as_deref(),
            &model,
            None,
        );
        handle.set_status("queued", None);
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
            allowed_tools: file.allowed_tools.clone(),
            system_prompt: file.system_prompt.clone(),
            worktree: file.worktree,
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

    fn list(&self) -> Vec<SubagentInfo> {
        let mut infos: Vec<SubagentInfo> = self
            .shared
            .handles
            .lock()
            .map(|handles| {
                handles
                    .values()
                    .filter_map(|handle| handle.info.lock().ok().map(|info| info.clone()))
                    .collect()
            })
            .unwrap_or_default();
        infos.sort_by(|left, right| left.id.cmp(&right.id));
        infos
    }

    fn send(&self, id: &str, message: &str, delivery: Delivery) -> Result<()> {
        let handle = self
            .handle(id)
            .with_context(|| format!("unknown subagent '{id}'"))?;
        handle.push(message.to_string(), delivery);
        Ok(())
    }

    fn stop(&self, id: &str) -> Result<()> {
        let handle = self
            .handle(id)
            .with_context(|| format!("unknown subagent '{id}'"))?;
        handle.interrupt.store(true, Ordering::SeqCst);
        handle.set_status("stopping", None);
        Ok(())
    }

    async fn wait(&self, id: &str, timeout: std::time::Duration) -> Result<SubagentOutput> {
        let handle = self
            .handle(id)
            .with_context(|| format!("unknown subagent '{id}'"))?;
        if let Ok(result) = handle.result.lock()
            && let Some(output) = result.clone()
        {
            return Ok(output);
        }
        if let Ok(error) = handle.error.lock()
            && let Some(error) = error.clone()
        {
            bail!("{error}");
        }
        let _ = tokio::time::timeout(timeout, handle.done.notified()).await;
        if let Ok(result) = handle.result.lock()
            && let Some(output) = result.clone()
        {
            return Ok(output);
        }
        if let Ok(error) = handle.error.lock()
            && let Some(error) = error.clone()
        {
            bail!("{error}");
        }
        bail!("subagent '{id}' is still running")
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TranscriptFile {
    id: String,
    description: String,
    agent: Option<String>,
    model: String,
    updated: i64,
    /// Per-run tool override, persisted so continuation uses the same set.
    #[serde(default)]
    allowed_tools: Vec<String>,
    /// Per-run system-prompt override, persisted for continuation.
    #[serde(default)]
    system_prompt: Option<String>,
    /// Whether the run happened in a throwaway worktree.
    #[serde(default)]
    worktree: bool,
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
    request: &SubagentRequest,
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
        agent: request.agent.clone(),
        model: model.to_string(),
        updated: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0),
        allowed_tools: request.allowed_tools.clone(),
        system_prompt: request.system_prompt.clone(),
        worktree: request.worktree,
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
    crate::agents::default_subagent_prompt(cwd)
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

    struct ScriptedProvider {
        responses: Mutex<std::collections::VecDeque<ChatResponse>>,
        tools_seen: Mutex<Vec<Vec<String>>>,
    }

    impl ScriptedProvider {
        fn new(responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses.into()),
                tools_seen: Mutex::new(Vec::new()),
            })
        }

        fn tool_names_seen(&self) -> Vec<Vec<String>> {
            self.tools_seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        fn base_url(&self) -> &str {
            "http://localhost"
        }

        async fn chat_stream(&self, request: ChatRequest) -> Result<ProviderStream> {
            self.tools_seen.lock().unwrap().push(
                request
                    .tools
                    .iter()
                    .map(|spec| spec.function.name.clone())
                    .collect(),
            );
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| ChatResponse {
                    content: "done".to_string(),
                    ..ChatResponse::default()
                });
            let (tx, stream) = ProviderStream::channel(4);
            tx.send(Ok(StreamEvent::Finished(response))).await.unwrap();
            drop(tx);
            Ok(stream)
        }

        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec!["scripted".to_string()])
        }
    }

    fn runner_with(
        dir: &Path,
        provider: Arc<dyn Provider>,
        config: Config,
        parent_deny_edits: bool,
        parent_write_allow: Vec<String>,
    ) -> SessionSubagentRunner {
        let ctx = ToolContext::from_config(dir, &ToolsConfig::default()).unwrap();
        SessionSubagentRunner::new(
            provider,
            "echo".to_string(),
            None,
            ToolRegistry::with_defaults(),
            ctx,
            Arc::new(config),
            EventBus::default(),
            0,
            parent_deny_edits,
            parent_write_allow,
        )
    }

    fn runner(dir: &Path) -> SessionSubagentRunner {
        runner_with(
            dir,
            Arc::new(EchoProvider),
            Config::default(),
            false,
            Vec::new(),
        )
    }

    fn write_agent(dir: &Path, name: &str, front_matter: &str) {
        std::fs::create_dir_all(dir.join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.join(format!(".palicode/agents/{name}.md")),
            format!("---\n{front_matter}\n---\nYou are a delegated writer."),
        )
        .unwrap();
    }

    fn write_call(path: &str, content: &str) -> ChatResponse {
        ChatResponse {
            content: String::new(),
            tool_calls: vec![crate::provider::ToolCall {
                id: format!("call_{path}"),
                name: "write_file".to_string(),
                arguments: serde_json::json!({"path": path, "content": content}).to_string(),
            }],
            ..ChatResponse::default()
        }
    }

    fn task_call(agent: &str, prompt: &str) -> ChatResponse {
        ChatResponse {
            content: String::new(),
            tool_calls: vec![crate::provider::ToolCall {
                id: "call_task".to_string(),
                name: "task".to_string(),
                arguments: serde_json::json!({
                    "description": "delegate",
                    "prompt": prompt,
                    "agent": agent,
                })
                .to_string(),
            }],
            ..ChatResponse::default()
        }
    }

    fn system_prompt_from_transcript(output: &SubagentOutput) -> String {
        let path = output.transcript_path.as_ref().unwrap();
        let data = std::fs::read(path).unwrap();
        let file: TranscriptFile = serde_json::from_slice(&data).unwrap();
        file.messages
            .iter()
            .find(|message| message.role == Role::System)
            .and_then(|message| message.content.clone())
            .unwrap()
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

    #[tokio::test]
    async fn named_agent_deny_edits_blocks_writes_when_delegated() {
        let dir = tempdir().unwrap();
        write_agent(
            dir.path(),
            "writer",
            "description: Writes files\ntools: [write_file]\ndeny_edits: true",
        );
        let mut config = Config::default();
        config.general.approval_mode = crate::config::ApprovalMode::FullAuto;
        let provider = ScriptedProvider::new(vec![
            write_call("note.txt", "nope"),
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let runner = runner_with(dir.path(), provider, config, false, Vec::new());
        let output = runner
            .run(SubagentRequest {
                description: "write".to_string(),
                prompt: "write note.txt".to_string(),
                agent: Some("writer".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!dir.path().join("note.txt").exists());
        let text = runner.transcript(&output.id).unwrap().join("\n");
        assert!(text.contains("cannot edit project files"));
    }

    #[tokio::test]
    async fn plan_parent_blocks_delegated_writes_outside_plan_file() {
        let dir = tempdir().unwrap();
        write_agent(
            dir.path(),
            "writer",
            "description: Writes files\ntools: [write_file]",
        );
        let mut config = Config::default();
        config.general.approval_mode = crate::config::ApprovalMode::FullAuto;
        let provider = ScriptedProvider::new(vec![
            write_call("other.txt", "nope"),
            write_call(".palicode/PLAN.md", "# Plan"),
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let runner = runner_with(
            dir.path(),
            provider,
            config,
            true,
            vec![".palicode/PLAN.md".to_string()],
        );
        let output = runner
            .run(SubagentRequest {
                description: "write".to_string(),
                prompt: "write the plan".to_string(),
                agent: Some("writer".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!dir.path().join("other.txt").exists());
        assert!(dir.path().join(".palicode/PLAN.md").exists());
        let text = runner.transcript(&output.id).unwrap().join("\n");
        assert!(text.contains("cannot edit project files"));
    }

    #[tokio::test]
    async fn plan_parent_blocks_grandchild_writes_outside_plan_file() {
        let dir = tempdir().unwrap();
        // The middle agent can delegate again, so the depth-2 runner must
        // inherit the plan parent's edit lock instead of the constructor's
        // default (deny_edits = false).
        write_agent(
            dir.path(),
            "delegator",
            "description: Delegates\ntools: [task, write_file]",
        );
        write_agent(
            dir.path(),
            "writer",
            "description: Writes files\ntools: [write_file]",
        );
        let mut config = Config::default();
        config.general.approval_mode = crate::config::ApprovalMode::FullAuto;
        // Keep the task tool in the child registry regardless of provider.
        config.general.model_profile = crate::config::ModelProfile::Full;
        let provider = ScriptedProvider::new(vec![
            task_call("writer", "write other.txt then the plan"),
            write_call("other.txt", "nope"),
            write_call(".palicode/PLAN.md", "# Plan"),
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let runner = runner_with(
            dir.path(),
            provider,
            config,
            true,
            vec![".palicode/PLAN.md".to_string()],
        );
        runner
            .run(SubagentRequest {
                description: "delegate".to_string(),
                prompt: "delegate the write".to_string(),
                agent: Some("delegator".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!dir.path().join("other.txt").exists());
        assert!(dir.path().join(".palicode/PLAN.md").exists());
    }

    #[tokio::test]
    async fn continuation_preserves_per_run_overrides() {
        let dir = tempdir().unwrap();
        let provider = ScriptedProvider::new(Vec::new());
        let runner = runner_with(
            dir.path(),
            provider.clone(),
            Config::default(),
            false,
            Vec::new(),
        );
        let first = runner
            .run(SubagentRequest {
                description: "read".to_string(),
                prompt: "first".to_string(),
                allowed_tools: vec!["read_file".to_string()],
                system_prompt: Some("CUSTOM SUBAGENT PROMPT".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let saved: TranscriptFile = serde_json::from_slice(
            &std::fs::read(first.transcript_path.as_ref().unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.allowed_tools, vec!["read_file".to_string()]);
        assert_eq!(
            saved.system_prompt.as_deref(),
            Some("CUSTOM SUBAGENT PROMPT")
        );
        assert!(!saved.worktree);

        runner.continue_agent(&first.id, "second").await.unwrap();
        let seen = provider.tool_names_seen();
        assert_eq!(seen.len(), 2, "both runs should reach the provider");
        for tools in &seen {
            assert_eq!(
                tools,
                &vec!["read_file".to_string()],
                "continuation must keep the per-run tool allowlist"
            );
        }
    }

    #[test]
    fn old_transcripts_load_with_default_overrides() {
        let data = serde_json::json!({
            "id": "agent_old",
            "description": "old",
            "agent": null,
            "model": "echo",
            "updated": 0,
            "messages": []
        });
        let file: TranscriptFile = serde_json::from_value(data).unwrap();
        assert!(file.allowed_tools.is_empty());
        assert!(file.system_prompt.is_none());
        assert!(!file.worktree);
    }

    #[tokio::test]
    async fn subagent_prompt_has_base_rules_and_context_but_no_delegation_index() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/conventions.md"),
            "Always use tabs.",
        )
        .unwrap();
        // A defined agent makes the primary delegation index non-empty, so its
        // absence below is meaningful.
        write_agent(
            dir.path(),
            "reviewer",
            "description: Reviews changes\ntools: [read_file]",
        );
        let runner = runner(dir.path());
        let output = runner
            .run(SubagentRequest {
                description: "look".to_string(),
                prompt: "hello".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let prompt = system_prompt_from_transcript(&output);
        assert!(prompt.contains("You are palicode"));
        assert!(prompt.contains("Never invent file contents"));
        assert!(!prompt.contains("Delegate with task"));
        assert!(prompt.contains("<conventions>"));
        assert!(prompt.contains("Always use tabs."));
        assert!(prompt.contains("read-only research subagent"));
    }

    #[tokio::test]
    async fn definition_max_steps_overrides_the_global_ceiling() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/agents/grinder.md"),
            "---\ndescription: Grinder\ntools: [write_file]\nmax_steps: 2\n---\nYou keep working.",
        )
        .unwrap();
        let provider = ScriptedProvider::new(
            (0..6)
                .map(|index| write_call(&format!("f{index}.txt"), "x"))
                .collect(),
        );
        let runner = runner_with(dir.path(), provider, Config::default(), false, Vec::new());
        let output = runner
            .run(SubagentRequest {
                description: "grind".to_string(),
                prompt: "go".to_string(),
                agent: Some("grinder".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        // The definition's max_steps: 2 stops the run well before the
        // scripted six calls would be exhausted.
        assert!(
            output.steps <= 3,
            "definition max_steps must bound the run, got {} steps",
            output.steps
        );
        assert!(output.tool_calls <= 2);
    }

    #[tokio::test]
    async fn definition_max_depth_zero_blocks_delegation_entirely() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/agents/solo.md"),
            "---\ndescription: Solo\ntools: [write_file]\nmax_depth: 0\n---\nYou work alone.",
        )
        .unwrap();
        let runner = runner(dir.path());
        let err = runner
            .run(SubagentRequest {
                description: "solo".to_string(),
                prompt: "go".to_string(),
                agent: Some("solo".to_string()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("recursion limit"),
            "max_depth: 0 must refuse to spawn, got: {err:#}"
        );
    }

    #[tokio::test]
    async fn child_activity_streams_to_the_parent_bus() {
        let dir = tempdir().unwrap();
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let provider = ScriptedProvider::new(vec![
            write_call("streamed.txt", "content"),
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let runner = SessionSubagentRunner::new(
            provider,
            "echo".to_string(),
            None,
            ToolRegistry::with_defaults(),
            ctx,
            Arc::new(Config::default()),
            bus.clone(),
            0,
            false,
            Vec::new(),
        );
        let output = runner
            .run(SubagentRequest {
                description: "stream".to_string(),
                prompt: "go".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(output.summary, "done");
        let mut activities = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let Event::SubagentActivity {
                description, line, ..
            } = event
            {
                activities.push((description, line));
            }
        }
        assert!(
            activities
                .iter()
                .any(|(description, line)| description == "stream" && line.contains("write_file")),
            "expected a live tool-call activity event, got: {activities:?}"
        );
    }

    #[tokio::test]
    async fn continued_agent_keeps_its_tool_restriction() {
        let dir = tempdir().unwrap();
        write_agent(
            dir.path(),
            "reader",
            "description: Reads files\ntools: [read_file]",
        );
        let provider = ScriptedProvider::new(Vec::new());
        let runner = runner_with(
            dir.path(),
            provider.clone(),
            Config::default(),
            false,
            Vec::new(),
        );
        let first = runner
            .run(SubagentRequest {
                description: "read".to_string(),
                prompt: "first".to_string(),
                agent: Some("reader".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        runner.continue_agent(&first.id, "second").await.unwrap();
        let seen = provider.tool_names_seen();
        assert!(seen.len() >= 2, "expected both runs to reach the provider");
        for tools in seen {
            assert_eq!(
                tools,
                vec!["read_file".to_string()],
                "continuation must keep the definition's tool subset"
            );
        }
    }
}
