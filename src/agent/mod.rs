//! Agent turn loop: plan -> think -> act -> observe -> reflect.
//!
//! Every event is rendered through the caller's sink and published on the
//! [`EventBus`] for future front-ends. Tool calls pass through the permission
//! engine and approval gate before execution.

pub mod best_of;
pub mod profile;
pub mod subagent;
pub mod tool_args;
pub mod worktree;

use crate::approval::{
    ApprovalRequest, ApprovalResponse, Approver, Decision, NonInteractiveApprover,
    PermissionEngine, subjects_for,
};
use crate::commands::CommandRegistry;
use crate::config::{ApprovalMode, Config, HookEvent, ModelProfile};
use crate::event::{Event, EventBus};
use crate::hooks::{HookEngine, HookOutcome};
use crate::memory::{self, ProjectMemory};
use crate::provider::types::Role;
use crate::provider::{
    ChatRequest, ChatResponse, ImageContent, Message, Provider, ToolCall, Usage,
};
use crate::token::{ContextUsage, estimate_json_tokens, estimate_tokens};
use crate::tools::file_state::FileStateCache;
use crate::tools::{SkillActivation, ToolContext, ToolOutput, ToolRegistry};
use crate::util::text::truncate_middle;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tracing::debug;

use self::subagent::SessionSubagentRunner;

/// Events emitted while a turn runs.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    TextDelta(String),
    ReasoningDelta(String),
    AssistantMessage,
    ToolCall {
        /// Correlates with the tool result; used by the event bus/TUI.
        #[allow(dead_code)]
        id: String,
        name: String,
        arguments: String,
    },
    ToolResult {
        /// Correlates with the tool call; used by the event bus/TUI.
        #[allow(dead_code)]
        id: String,
        name: String,
        output: String,
        is_error: bool,
        duration_ms: u128,
        /// Structured details (exit code, bytes, truncation, spill path).
        metadata: crate::tools::OutputMetadata,
    },
    PermissionDenied {
        tool: String,
        reason: String,
    },
    PlanSubmitted {
        path: String,
        content: String,
    },
    PlanStateChanged {
        state: PlanState,
    },
    Status(String),
    Diff {
        /// Kept for the Phase 3 diff pane; the REPL shows the tool summary.
        #[allow(dead_code)]
        tool: String,
        #[allow(dead_code)]
        diff: String,
    },
    Usage(Usage),
    ResponseStats {
        duration_ms: u128,
        completion_tokens: u64,
        estimated: bool,
        model: String,
    },
    StepLimit {
        steps: usize,
    },
    /// The turn stopped early and a final answer was written.
    TurnStopped {
        reason: StopReason,
    },
}

/// Why a turn ended. Only `Completed` means the model finished normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopReason {
    #[default]
    Completed,
    NoProgress,
    StepCap,
    TimeCap,
    TokenCap,
    ToolCap,
    EmptyResponse,
    Truncated,
}

impl StopReason {
    pub fn is_partial(self) -> bool {
        self != StopReason::Completed
    }

    pub fn label(self) -> &'static str {
        match self {
            StopReason::Completed => "completed",
            StopReason::NoProgress => "no progress",
            StopReason::StepCap => "step cap",
            StopReason::TimeCap => "time cap",
            StopReason::TokenCap => "token cap",
            StopReason::ToolCap => "tool cap",
            StopReason::EmptyResponse => "empty response",
            StopReason::Truncated => "output truncated",
        }
    }

    fn directive(self) -> &'static str {
        match self {
            StopReason::Completed => "Finish the answer.",
            StopReason::NoProgress => {
                "The previous steps repeated work or produced no new information."
            }
            StopReason::StepCap => "The configured step cap was reached.",
            StopReason::TimeCap => "The turn time limit was reached.",
            StopReason::TokenCap => "The turn token limit was reached.",
            StopReason::ToolCap => "The configured tool-call cap was reached.",
            StopReason::EmptyResponse => "The previous response contained no answer text.",
            StopReason::Truncated => "The previous response was cut off by the output limit.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlanState {
    #[default]
    Inactive,
    Planning,
    Review,
    Approved,
}

impl PlanState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Planning => "planning",
            Self::Review => "review",
            Self::Approved => "approved",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "inactive" | "off" | "" => Some(Self::Inactive),
            "planning" | "plan" | "active" => Some(Self::Planning),
            "review" | "pending" => Some(Self::Review),
            "approved" | "done" => Some(Self::Approved),
            _ => None,
        }
    }
}

/// Per-turn anti-loop bookkeeping.
#[derive(Debug, Default)]
struct TurnProgress {
    /// Canonical tool signature -> (calls, mutation epoch when last seen).
    signatures: HashMap<String, (u32, u32)>,
    /// Hashes of read-only results already returned this turn.
    result_hashes: HashMap<u64, u32>,
    tool_calls: u32,
    read_only_calls: u32,
    mutations: u32,
    consecutive_unproductive: u32,
    warned: bool,
    research_nudged: bool,
}

pub type EventSink<'a> = &'a mut (dyn FnMut(AgentEvent) + Send);

/// Receives durable conversation snapshots (implemented by the SQLite layer).
pub trait CheckpointSink: Send + Sync {
    fn checkpoint(&self, messages: &[Message], kind: &str);
}

/// One tool invocation from the current turn, for `--output-format json`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolRunRecord {
    pub id: String,
    pub name: String,
    pub output: String,
    pub is_error: bool,
    pub duration_ms: u64,
    pub metadata: crate::tools::OutputMetadata,
}

/// A tool call that passed pre-checks and is ready to execute.
#[derive(Debug, Clone)]
struct PreparedToolCall {
    call: ToolCall,
    args: Value,
    started: Instant,
    /// Set when authorization failed; the call still records a result.
    pre_error: Option<String>,
    /// What the argument repair pipeline changed, if anything.
    repair_note: Option<String>,
    /// True when an identical read-only call was short-circuited.
    repeated: bool,
}

impl PreparedToolCall {
    fn is_pre_failed(&self) -> bool {
        self.pre_error.is_some()
    }
}

#[derive(Debug, Clone)]
enum Prepared {
    Ready(PreparedToolCall),
    Finished {
        call: ToolCall,
        output: std::result::Result<ToolOutput, String>,
        duration_ms: u128,
        repeated: bool,
    },
}

/// Per-turn options.
#[derive(Debug, Clone, Default)]
pub struct TurnOptions {
    /// 1-based plan step currently executing. Its approval gates mutations.
    pub plan_step: Option<usize>,
    /// Tools pre-approved for this one turn (custom command `allowed-tools`).
    pub allowed_tools: Vec<String>,
    /// Optional model override for this turn (skill frontmatter).
    pub model: Option<String>,
    /// Files declared by the active plan step (scope guard).
    pub scope_files: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TurnResult {
    pub text: String,
    pub steps: usize,
    pub tool_calls: usize,
    pub stop_reason: StopReason,
}

impl TurnResult {
    pub fn partial(&self) -> bool {
        self.stop_reason.is_partial()
    }
}

pub struct AgentSession {
    provider: Arc<dyn Provider>,
    model: String,
    /// Capability profile resolved from the provider/model at construction.
    profile: ModelProfile,
    /// Currently selected primary agent, if any.
    active_agent: Option<String>,
    /// Deny file edits for the active agent unless the path is in `write_allow`.
    deny_edits: bool,
    /// Exact paths writable even when edits are denied (plan agent).
    write_allow: Vec<String>,
    /// Model to restore when switching back to an agent without a model.
    previous_model: Option<String>,
    /// Approval mode to restore when switching back to an agent without one.
    previous_approval: Option<ApprovalMode>,
    /// The user/default base prompt, restored for the built-in build agent.
    default_base_system_prompt: String,
    /// The registry before profile filtering, so provider switches can widen it.
    full_registry: ToolRegistry,
    base_max_read_lines: usize,
    base_max_output_bytes: usize,
    effort: Option<String>,
    registry: ToolRegistry,
    ctx: ToolContext,
    messages: Vec<Message>,
    max_steps: usize,
    max_output_tokens: u32,
    max_tool_calls: u32,
    max_tool_result_chars: usize,
    no_progress_warn: u32,
    no_progress_stop: u32,
    research_reminder_calls: u32,
    critic_model: String,
    progress: TurnProgress,
    truncation_continuations: u32,
    length_retries: u32,
    /// The user-configured prompt, before project memory is appended.
    base_system_prompt: String,
    system_prompt: String,
    permissions: PermissionEngine,
    approver: Arc<dyn Approver>,
    bus: EventBus,
    config: Arc<Config>,
    depth: usize,
    checkpoint_sink: Option<Arc<dyn CheckpointSink>>,
    compact_after_chars: usize,
    compact_keep_messages: usize,
    verify_command: Option<String>,
    verify_retries: usize,
    memory: ProjectMemory,
    loaded_rules: HashSet<PathBuf>,
    pending_reminders: Vec<String>,
    file_state: HashMap<PathBuf, FileStamp>,
    memory_tokens: u64,
    hooks: HookEngine,
    started: bool,
    stop_continuations: usize,
    commands: CommandRegistry,
    active_skill: Option<SkillActivation>,
    interrupt: Arc<AtomicBool>,
    total_prompt_tokens: u64,
    total_completion_tokens: u64,
    total_cache_read_tokens: u64,
    total_cache_write_tokens: u64,
    max_budget_usd: Option<f64>,
    budget_exceeded: bool,
    step_limit_reached: bool,
    /// Tool invocations from the current turn (JSON output schema).
    tool_results: Vec<ToolRunRecord>,
    /// Per-turn count of identical failing calls, for loop detection.
    failure_counts: HashMap<String, u32>,
    loop_detections: u32,
    /// Diffs produced by tools this turn (for the self-critique pass).
    turn_diffs: Vec<String>,
    critiques: usize,
    /// Files declared by the active plan step, for the scope guard.
    scope_files: Vec<String>,
    scope_warned: HashSet<String>,
    /// Paths mutated during the current turn (for test-impact narrowing).
    turn_files: HashSet<String>,
    /// Paths mutated during this session (pinned across compaction).
    changed_files: HashSet<String>,
    last_verify: Option<VerifyOutcome>,
    /// Capability profile of the active primary agent.
    active_capability: crate::agents::AgentCapability,
    /// Optional durable analytics sink (usage, tool, and permission events).
    telemetry_store: Option<crate::state::StateStore>,
    /// Opt-in OTLP exporter.
    otel: Option<crate::otel::OtelExporter>,
    /// Monotonic turn counter used by analytics rows.
    turn_index: u64,
    /// Current plan-mode state and plan file.
    plan_state: PlanState,
    plan_path: Option<String>,
    plan_revision: u32,
    plan_submitted_turn: bool,
    /// Wall-clock start of the session, for the status line.
    created_at: Instant,
    /// Start of the most recent turn, for the status line.
    turn_started_at: Option<Instant>,
}

/// Result of a verification command.
#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub command: String,
    pub success: bool,
    /// Truncated stdout/stderr suitable for feeding back to the model.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn capture(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
        })
    }
}

impl AgentSession {
    pub fn new(
        provider: Arc<dyn Provider>,
        model: String,
        registry: ToolRegistry,
        ctx: ToolContext,
        config: &Config,
    ) -> Self {
        Self::new_internal(
            provider,
            model,
            registry,
            ctx,
            Arc::new(config.clone()),
            EventBus::default(),
            0,
        )
    }

    pub(crate) fn new_internal(
        provider: Arc<dyn Provider>,
        model: String,
        registry: ToolRegistry,
        ctx: ToolContext,
        config: Arc<Config>,
        bus: EventBus,
        depth: usize,
    ) -> Self {
        let profile =
            profile::resolve_profile(config.general.model_profile, provider.name(), &model);
        debug!(
            provider = provider.name(),
            model = %model,
            profile = %profile,
            "resolved capability profile"
        );
        let full_registry = registry.clone();
        let registry = registry.for_profile(profile);
        let mut ctx = ctx;
        ctx.model = model.clone();
        ctx.semantic = config.semantic.clone();
        ctx.retrieval = config.retrieval.clone();
        ctx.additional_roots = config
            .permissions
            .additional_directories
            .iter()
            .map(|root| {
                if root.is_absolute() {
                    root.clone()
                } else {
                    ctx.cwd.join(root)
                }
            })
            .collect();
        ctx.allow_external = !ctx.additional_roots.is_empty();
        let base_max_read_lines = ctx.max_read_lines;
        let base_max_output_bytes = ctx.max_output_bytes;
        profile::apply_context_limits(&mut ctx, profile);
        let mut base_system_prompt = config
            .general
            .system_prompt
            .clone()
            .unwrap_or_else(|| default_system_prompt(&ctx.cwd));
        match config.output.style.trim().to_ascii_lowercase().as_str() {
            "concise" => base_system_prompt.push_str(
                "\n\nOutput style: concise. Lead with the outcome, keep explanations short, and avoid restating tool output.",
            ),
            "verbose" => base_system_prompt.push_str(
                "\n\nOutput style: verbose. Explain decisions and tradeoffs, include relevant verification details, and summarize what changed.",
            ),
            _ => {}
        }
        let memory = ProjectMemory::load(&ctx.cwd, &config.memory, config.project_trusted);
        // Tool-conditional rules are derived from the session registry, so they
        // always match the tools that are actually available.
        let base_with_rules = apply_tool_conditional_rules(
            &base_system_prompt,
            registry.get("task").is_some(),
            registry.get("ask_user").is_some(),
        );
        let mut system_prompt = compose_system_prompt(&base_with_rules, &memory, &ctx);
        append_context_sections(&mut system_prompt, &ctx.cwd, profile);
        if let Some(durable) = crate::memory::v2::render_prompt(&ctx.cwd) {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&durable);
        }
        let memory_tokens =
            crate::token::estimate_message_tokens(provider.name(), &model, &memory.render_prompt());
        let messages = vec![Message::system(system_prompt.clone())];
        let permissions =
            PermissionEngine::new(config.general.approval_mode, &config.permissions, &ctx.cwd);
        // Subagents and headless sessions cannot prompt; anything that still
        // needs approval is denied rather than silently allowed.
        let approver: Arc<dyn Approver> = Arc::new(NonInteractiveApprover::default());
        let compact_after_chars = config.general.compact_after_chars;
        let compact_keep_messages = config.general.compact_keep_messages;
        let (compact_after_chars, compact_keep_messages) = calibrate_compaction(
            &config,
            provider.name(),
            &model,
            profile,
            compact_after_chars,
            compact_keep_messages,
        );
        let verify_command = config.general.verify_command.clone();
        let verify_retries = config.general.verify_retries;
        let loaded_rules = memory.always_rules().map(|rule| rule.id.clone()).collect();

        let hooks = build_hook_engine(&config, &ctx.cwd, &ctx.shell);
        let commands = CommandRegistry::load(&ctx.cwd, config.project_trusted);
        let effort = config.general.reasoning_effort.clone();
        let otel = crate::otel::OtelExporter::from_config(&config.telemetry);
        let mut session = Self {
            provider,
            model,
            profile,
            active_agent: Some("build".to_string()),
            deny_edits: false,
            write_allow: Vec::new(),
            previous_model: None,
            previous_approval: None,
            default_base_system_prompt: base_system_prompt.clone(),
            full_registry,
            base_max_read_lines,
            base_max_output_bytes,
            effort,
            registry,
            ctx,
            messages,
            max_steps: config.general.max_steps,
            max_output_tokens: config.general.max_output_tokens,
            max_tool_calls: config.general.max_tool_calls,
            max_tool_result_chars: config.general.max_tool_result_chars,
            no_progress_warn: config.general.no_progress_warn,
            no_progress_stop: config.general.no_progress_stop,
            research_reminder_calls: config.general.research_reminder_calls,
            critic_model: config.general.critic_model.clone(),
            progress: TurnProgress::default(),
            truncation_continuations: 0,
            length_retries: 0,
            base_system_prompt,
            system_prompt,
            permissions,
            approver,
            bus,
            config,
            depth,
            checkpoint_sink: None,
            compact_after_chars,
            compact_keep_messages,
            verify_command,
            verify_retries,
            memory,
            loaded_rules,
            pending_reminders: Vec::new(),
            file_state: HashMap::new(),
            memory_tokens,
            hooks,
            started: false,
            stop_continuations: 0,
            commands,
            active_skill: None,
            interrupt: Arc::new(AtomicBool::new(false)),
            total_prompt_tokens: 0,
            total_completion_tokens: 0,
            total_cache_read_tokens: 0,
            total_cache_write_tokens: 0,
            max_budget_usd: None,
            budget_exceeded: false,
            step_limit_reached: false,
            tool_results: Vec::new(),
            failure_counts: HashMap::new(),
            loop_detections: 0,
            turn_diffs: Vec::new(),
            critiques: 0,
            scope_files: Vec::new(),
            scope_warned: HashSet::new(),
            turn_files: HashSet::new(),
            changed_files: HashSet::new(),
            last_verify: None,
            active_capability: crate::agents::AgentCapability::All,
            plan_state: PlanState::Inactive,
            plan_path: None,
            plan_revision: 1,
            plan_submitted_turn: false,
            telemetry_store: None,
            otel,
            turn_index: 0,
            created_at: Instant::now(),
            turn_started_at: None,
        };
        if let Some(otel) = &session.otel {
            otel.record_log(
                9,
                "session.start",
                session.otel_attributes(vec![("agent", "build".to_string())]),
            );
        }
        session.active_capability = session
            .config
            .agents
            .get("build")
            .and_then(|policy| policy.capability.as_deref())
            .and_then(crate::agents::AgentCapability::parse)
            .unwrap_or(crate::agents::AgentCapability::All);
        session.apply_agent_policy("build");
        session.install_subagent();
        session
    }

    fn install_subagent(&mut self) {
        // Never let the runner hold a context that already owns the runner.
        self.ctx.subagent = None;
        if self.depth < subagent::MAX_SUBAGENT_DEPTH && self.registry.get("task").is_some() {
            let runner = SessionSubagentRunner::new(
                Arc::clone(&self.provider),
                self.model.clone(),
                self.effort.clone(),
                self.registry.clone(),
                self.ctx.clone(),
                Arc::clone(&self.config),
                self.bus.clone(),
                self.depth + 1,
                self.deny_edits,
                self.write_allow.clone(),
            );
            self.ctx.subagent = Some(Arc::new(runner));
        }
    }

    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Effective capability profile for this session.
    pub fn profile(&self) -> ModelProfile {
        self.profile
    }

    /// Name of the active primary agent, if one has been selected.
    pub fn active_agent(&self) -> Option<&str> {
        self.active_agent.as_deref()
    }

    fn agent_definition(&self, name: &str) -> Option<crate::agents::AgentDefinition> {
        self.ctx
            .agents
            .lock()
            .ok()
            .and_then(|agents| agents.get(name).cloned())
    }

    fn active_registry(&self) -> ToolRegistry {
        let base = self.full_registry.clone();
        let Some(agent) = self
            .active_agent
            .as_deref()
            .and_then(|name| self.agent_definition(name))
        else {
            return base.for_profile(self.profile);
        };
        let mut registry = if agent.tools.is_empty() {
            base
        } else {
            base.subset(&agent.tools)
        };
        if self.active_capability != crate::agents::AgentCapability::All {
            registry = registry.subset_names(capability_tools(self.active_capability));
        }
        if !agent.deny.is_empty() {
            registry = registry.without(&agent.deny);
        }
        registry.for_profile(self.profile)
    }

    /// Switch the primary agent without clearing the conversation.
    pub fn set_primary_agent(&mut self, agent: &crate::agents::AgentDefinition) -> bool {
        if agent.mode != crate::agents::AgentMode::Primary {
            return false;
        }
        let same = self.active_agent.as_deref() == Some(agent.name.as_str());
        self.active_agent = Some(agent.name.clone());
        self.active_capability = self
            .config
            .agents
            .get(&agent.name)
            .and_then(|policy| policy.capability.as_deref())
            .and_then(crate::agents::AgentCapability::parse)
            .unwrap_or(agent.capability);
        self.apply_agent_policy(&agent.name);

        let builtin = agent.source == crate::agents::AgentSource::BuiltIn;
        if builtin && agent.name == "plan" {
            self.plan_state = PlanState::Planning;
            self.persist_plan_state();
        }
        if let Some(model) = &agent.model {
            if self.previous_model.is_none() {
                self.previous_model = Some(self.model.clone());
            }
            if self.model != *model {
                self.model = model.clone();
                self.bus
                    .publish(Event::Status(format!("model: {}", self.model)));
            }
        } else if !builtin && let Some(previous) = self.previous_model.take() {
            self.model = previous;
        }

        if let Some(mode) = agent.approval {
            if self.previous_approval.is_none() {
                self.previous_approval = Some(self.approval_mode());
            }
            self.set_approval_mode(mode);
        } else if agent.name == "build" && builtin {
            // Build always starts writable, never inheriting Plan's read-only
            // policy from a previous switch.
            self.previous_approval = None;
            let build_mode = match self.config.general.approval_mode {
                ApprovalMode::Plan | ApprovalMode::DontAsk => ApprovalMode::AutoEdit,
                mode => mode,
            };
            self.set_approval_mode(build_mode);
        } else if let Some(previous) = self.previous_approval.take() {
            self.set_approval_mode(previous);
        }

        self.base_system_prompt = {
            let mut base = self.default_base_system_prompt.clone();
            if !agent.prompt.trim().is_empty() {
                base.push_str("\n\n");
                base.push_str(agent.prompt.trim());
            }
            base
        };
        self.deny_edits = agent.deny_edits;
        self.write_allow = agent.write_allow.clone();
        self.refresh_profile();
        // `refresh_profile` rebuilds the registry; reinstall the runner after
        // the edit policy changes so it never holds stale policy or tools.
        self.install_subagent();
        if !same {
            self.pending_reminders.push(format!(
                "Primary agent switched to '{}'. Follow its role and tool restrictions.",
                agent.name
            ));
        }
        self.bus
            .publish(Event::Status(format!("agent: {}", agent.name)));
        true
    }

    pub fn plan_state(&self) -> PlanState {
        self.plan_state
    }

    pub fn plan_path(&self) -> Option<&str> {
        self.plan_path.as_deref()
    }

    pub fn plan_revision(&self) -> u32 {
        self.plan_revision
    }

    pub fn restore_plan_state(&mut self, state: PlanState, path: Option<String>, revision: u32) {
        self.plan_state = state;
        self.plan_path = path;
        self.plan_revision = revision.max(1);
    }

    pub fn set_plan_state(&mut self, state: PlanState) {
        self.plan_state = state;
        self.bus
            .publish(Event::Status(format!("plan state: {}", state.as_str())));
        self.persist_plan_state();
    }

    fn persist_plan_state(&self) {
        let Some(store) = &self.telemetry_store else {
            return;
        };
        let _ = store.save_plan_state(
            &self.ctx.session_id,
            self.plan_state.as_str(),
            self.plan_path.as_deref(),
            self.plan_revision,
        );
    }

    /// Approve the current plan and switch to the build agent.
    pub fn approve_plan(&mut self) -> Result<()> {
        if self.plan_state != PlanState::Review {
            bail!("there is no plan waiting for approval");
        }
        self.plan_state = PlanState::Approved;
        self.plan_revision = self.plan_revision.saturating_add(1);
        self.deny_edits = false;
        self.write_allow.clear();
        self.set_primary_agent_by_name("build")?;
        self.plan_state = PlanState::Approved;
        self.persist_plan_state();
        if let Some(store) = &self.telemetry_store {
            let _ = store.record_plan_event(&self.ctx.session_id, "approved", self.plan_revision);
        }
        let plan_pointer = match &self.plan_path {
            Some(path) => {
                let relative = self.ctx.display(std::path::Path::new(path));
                format!(
                    " First re-read the approved plan at {relative} and follow its steps in order."
                )
            }
            None => " First re-read the approved plan in .palicode/PLAN.md and follow its steps \
                      in order."
                .to_string(),
        };
        self.pending_reminders.push(format!(
            "The user approved the plan. Implement it, verify each step, and report evidence.{plan_pointer}"
        ));
        Ok(())
    }

    /// Keep planning and feed the user's line comments back to the model.
    pub fn request_plan_changes(&mut self, comments: &str) {
        self.plan_state = PlanState::Planning;
        self.plan_revision = self.plan_revision.saturating_add(1);
        if let Some(store) = &self.telemetry_store {
            let _ = store.record_plan_event(
                &self.ctx.session_id,
                "changes_requested",
                self.plan_revision,
            );
        }
        let comments = comments.trim();
        if !comments.is_empty() {
            self.pending_reminders.push(format!(
                "The user requested plan changes:\n{comments}\nRevise the plan file and call submit_plan again."
            ));
        }
        self.persist_plan_state();
    }

    /// Apply the `[agents.<name>]` policy table to this session's engine.
    pub fn apply_agent_policy(&mut self, name: &str) {
        let rules = self
            .config
            .agents
            .get(name)
            .map(|policy| policy.policy.clone())
            .unwrap_or_default();
        self.permissions.set_agent_policy(rules);
    }

    pub fn set_primary_agent_by_name(&mut self, name: &str) -> Result<()> {
        let Some(agent) = self.agent_definition(name) else {
            let available: Vec<String> = self
                .ctx
                .agents
                .lock()
                .map(|agents| {
                    agents
                        .primary_agents()
                        .iter()
                        .map(|agent| agent.name.clone())
                        .collect()
                })
                .unwrap_or_default();
            bail!(
                "unknown agent '{name}' (primary agents: {})",
                available.join(", ")
            );
        };
        if agent.mode != crate::agents::AgentMode::Primary {
            bail!("'{name}' is a subagent; delegate to it with the task tool");
        }
        if self.set_primary_agent(&agent) {
            Ok(())
        } else {
            bail!("cannot activate agent '{name}'")
        }
    }

    /// Exact-path write allowance (used by the plan agent for its plan file).
    fn write_allowed(&self, name: &str, args: &Value) -> bool {
        if !is_mutation_tool(name) || self.write_allow.is_empty() {
            return false;
        }
        let paths = mutation_paths(name, args);
        !paths.is_empty() && paths.iter().all(|path| self.allowed_write_path(path))
    }

    fn allowed_write_path(&self, path: &str) -> bool {
        if std::path::Path::new(path)
            .components()
            .any(|component| component == std::path::Component::ParentDir)
        {
            return false;
        }
        let Ok(resolved) = self.ctx.resolve(path) else {
            return false;
        };
        let cwd = self
            .ctx
            .cwd
            .canonicalize()
            .unwrap_or_else(|_| self.ctx.cwd.clone());
        for entry in &self.write_allow {
            let relative = std::path::Path::new(entry);
            if relative
                .components()
                .any(|component| component == std::path::Component::ParentDir)
            {
                continue;
            }
            let target = cwd.join(relative);
            if resolved != target {
                continue;
            }
            // Reject symlinked components anywhere along the allowed path.
            let mut current = cwd.clone();
            let mut symlink = false;
            for component in relative.components() {
                current.push(component);
                if let Ok(metadata) = std::fs::symlink_metadata(&current)
                    && metadata.file_type().is_symlink()
                {
                    symlink = true;
                    break;
                }
            }
            if !symlink {
                return true;
            }
        }
        false
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        self.model = model.into();
        self.refresh_profile();
    }

    /// Re-resolve the capability profile after a provider or model change.
    fn refresh_profile(&mut self) {
        let profile = profile::resolve_profile(
            self.config.general.model_profile,
            self.provider.name(),
            &self.model,
        );
        self.profile = profile;
        self.registry = self.active_registry();
        let (read_lines, output_bytes) = profile::context_limits(
            profile,
            self.base_max_read_lines,
            self.base_max_output_bytes,
        );
        self.ctx.max_read_lines = read_lines;
        self.ctx.max_output_bytes = output_bytes;
        self.install_subagent();
        self.recompose_system_prompt();
    }

    pub fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    pub fn set_effort(&mut self, effort: Option<String>) {
        self.effort = effort;
    }

    pub fn set_checkpoint_sink(&mut self, sink: Arc<dyn CheckpointSink>) {
        // The caller has already imported any persisted history. Persisting an
        // empty snapshot here would race a deferred hydration and could wipe
        // the session, so the first write happens at the next real checkpoint.
        self.checkpoint_sink = Some(sink);
    }

    fn checkpoint(&self, kind: &str) {
        if let Some(sink) = &self.checkpoint_sink {
            sink.checkpoint(&self.messages, kind);
        }
    }

    pub fn verify_command(&self) -> Option<&str> {
        self.verify_command.as_deref()
    }

    pub fn verify_retries(&self) -> usize {
        self.verify_retries
    }

    /// Run one verification command in the workspace.
    ///
    /// Shared by plan execution and the automatic post-edit check in the turn
    /// loop. Output is truncated so it can be fed back to the model.
    pub async fn run_verification(&self, command: &str) -> Result<VerifyOutcome> {
        let ctx = self.context();
        let mut builder = tokio::process::Command::new(&ctx.shell);
        builder
            .arg("-c")
            .arg(command)
            .current_dir(&ctx.cwd)
            .env("NO_COLOR", "1")
            .env("TERM", "dumb");
        let output =
            crate::tools::process::run(builder, Duration::from_secs(600), ctx.max_output_bytes)
                .await?;
        let success = output.success();
        let mut detail = String::new();
        if !output.stdout.trim().is_empty() {
            detail.push_str("stdout:\n");
            detail.push_str(output.stdout.trim());
            detail.push('\n');
        }
        if !output.stderr.trim().is_empty() {
            detail.push_str("stderr:\n");
            detail.push_str(output.stderr.trim());
            detail.push('\n');
        }
        detail = truncate_middle(&detail, 6_000);
        Ok(VerifyOutcome {
            command: command.to_string(),
            success,
            detail,
        })
    }

    /// One-shot completion with no tools and no streaming to the UI.
    async fn complete_once(&mut self, request: ChatRequest, kind: &str) -> Result<String> {
        let started = Instant::now();
        let mut stream = self.provider.chat_stream(request).await?;
        let mut content = String::new();
        while let Some(event) = stream.next().await {
            match event? {
                crate::provider::StreamEvent::TextDelta(delta) => content.push_str(&delta),
                crate::provider::StreamEvent::ReasoningDelta(_) => {}
                crate::provider::StreamEvent::Finished(finished) => {
                    if !finished.content.is_empty() {
                        content = finished.content;
                    }
                    if let Some(usage) = finished.usage {
                        self.record_usage(usage);
                        self.record_usage_event(usage, kind, started.elapsed().as_millis(), 0);
                    }
                    break;
                }
            }
        }
        Ok(content)
    }

    /// Review the turn's diffs before claiming the task is done.
    async fn critique_turn(&mut self) -> Result<String> {
        let diff = truncate_middle(&self.turn_diffs.join("\n\n"), 24_000);
        let mut review_prompt = String::from(
            "You are a strict code reviewer. Review the diff for concrete bugs, missing tests, \
             or broken verification. Reply with short bullets, or exactly OK when the change \
             is sound.",
        );
        if let Some(conventions) = crate::context::conventions::load(&self.ctx.cwd) {
            review_prompt.push_str("\n\nProject conventions:\n");
            review_prompt.push_str(&conventions);
        }
        let request = ChatRequest {
            model: if self.critic_model.trim().is_empty() {
                self.model.clone()
            } else {
                self.critic_model.clone()
            },
            messages: vec![
                Message::system(review_prompt),
                Message::user(format!("Diff:\n{diff}")),
            ],
            tools: Vec::new(),
            temperature: None,
            max_tokens: Some(800),
            effort: None,
            prompt_cache: false,
        };
        let text = self.complete_once(request, "critic").await?;
        let text = text.trim();
        let lower = text.to_ascii_lowercase();
        if text.is_empty()
            || lower == "ok"
            || lower.starts_with("ok\n")
            || (lower.contains("no issues") && text.chars().count() < 40)
            || (lower.contains("looks good") && text.chars().count() < 40)
        {
            return Ok(String::new());
        }
        Ok(text.to_string())
    }

    /// Run the configured verification command, if any.
    pub async fn run_verify(&self) -> Option<Result<VerifyOutcome>> {
        let command = self.verify_command.clone()?;
        Some(self.run_verification(&command).await)
    }

    /// Unfinished todos, bounded for reminders.
    pub fn pending_todos(&self) -> Vec<String> {
        self.ctx
            .todos
            .lock()
            .map(|todos| {
                todos
                    .iter()
                    .filter(|todo| todo.status != "completed")
                    .map(|todo| todo.content.clone())
                    .take(8)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn check_scope(&mut self, name: &str, args: &Value) {
        if !self.config.general.scope_guard || self.scope_files.is_empty() {
            return;
        }
        for path in mutation_paths(name, args) {
            if scope_allows(&path, &self.scope_files) || self.scope_warned.contains(&path) {
                continue;
            }
            if self.scope_warned.len() >= 5 {
                break;
            }
            self.scope_warned.insert(path.clone());
            self.pending_reminders.push(format!(
                "Scope guard: modified '{path}' outside the active plan step files ({}). \
                 Confirm this is necessary or update the plan before continuing.",
                self.scope_files.join(", ")
            ));
            self.bus
                .publish(Event::Status(format!("scope: {path} outside plan step")));
        }
    }

    fn loop_guard(&self, call: &ToolCall) -> Option<String> {
        let count = self
            .failure_counts
            .get(&tool_signature(call))
            .copied()
            .unwrap_or(0);
        (count >= 2).then(|| {
            format!(
                "loop detected: `{}` was already called with identical arguments and failed twice. \
                 Do not repeat it. Change the arguments, choose a different tool, or stop and explain what is blocked.",
                call.name
            )
        })
    }

    /// Summarize older history once it grows beyond the configured threshold.
    pub async fn maybe_compact(&mut self) -> Result<bool> {
        self.compact(false, None).await
    }

    /// Force a compaction, optionally focusing the summary on `instructions`.
    /// Used by `/compact` and by reactive recovery when the provider reports
    /// that the context window is full.
    pub async fn force_compact(&mut self, instructions: Option<&str>) -> Result<bool> {
        self.compact(true, instructions).await
    }

    async fn compact(&mut self, force: bool, instructions: Option<&str>) -> Result<bool> {
        let chars: usize = self
            .messages
            .iter()
            .map(|message| {
                message.content.as_ref().map_or(0, String::len)
                    + message
                        .tool_calls
                        .iter()
                        .map(|call| call.name.len() + call.arguments.len())
                        .sum::<usize>()
            })
            .sum();
        let usage = self.context_usage();
        let near_window = usage.window > 0 && usage.total() * 10 >= usage.window * 8;
        if !force && chars < self.compact_after_chars && !near_window {
            return Ok(false);
        }
        if !force && self.messages.len() <= self.compact_keep_messages + 2 {
            return Ok(false);
        }

        let keep = self.compact_keep_messages.max(2);
        let mut keep_start = self.messages.len().saturating_sub(keep);
        while keep_start < self.messages.len() && self.messages[keep_start].role != Role::User {
            keep_start += 1;
        }
        if keep_start >= self.messages.len() {
            keep_start = self.messages.len().saturating_sub(keep);
        }
        if keep_start <= 1
            && let Some(last_user) = self
                .messages
                .iter()
                .rposition(|message| message.role == Role::User)
            && last_user > 1
        {
            keep_start = last_user;
        }
        if keep_start <= 1 {
            return Ok(false);
        }

        let precompact = self
            .run_hook(
                HookEvent::PreCompact,
                None,
                serde_json::json!({
                    "message_count": self.messages.len(),
                    "instructions": instructions,
                }),
            )
            .await;
        if precompact.blocked && !force {
            bail!(
                "compaction blocked by PreCompact hook: {}",
                precompact
                    .reason
                    .unwrap_or_else(|| "no reason given".to_string())
            );
        }

        let transcript = render_transcript(&self.messages[1..keep_start]);
        let mut prompt = COMPACTOR_PROMPT.to_string();
        if let Some(instructions) = instructions.map(str::trim).filter(|text| !text.is_empty()) {
            prompt.push_str("\n\nAdditional user instructions for this summary:\n");
            prompt.push_str(instructions);
        }
        let request = ChatRequest {
            model: self.model.clone(),
            messages: vec![Message::system(prompt), Message::user(transcript)],
            tools: Vec::new(),
            temperature: Some(0.1),
            max_tokens: Some(1_500),
            effort: None,
            prompt_cache: false,
        };
        let started = Instant::now();
        let response = self
            .provider
            .chat(request)
            .await
            .context("context compaction request failed")?;
        if let Some(usage) = response.usage {
            self.record_usage(usage);
            self.record_usage_event(usage, "compaction", started.elapsed().as_millis(), 0);
        }
        let summary = response.content.trim();
        if summary.is_empty() {
            bail!("context compactor returned an empty summary");
        }

        let system = self
            .messages
            .first()
            .cloned()
            .unwrap_or_else(|| Message::system(self.system_prompt.clone()));
        let mut compacted = Vec::with_capacity(2 + self.messages.len() - keep_start);
        compacted.push(system);
        compacted.push(Message::system(format!(
            "[context summary of earlier work]\n{summary}"
        )));
        if let Some(pinned) = self.pinned_context() {
            compacted.push(Message::system(format!("[pinned context]\n{pinned}")));
        }
        compacted.extend_from_slice(&self.messages[keep_start..]);
        self.messages = compacted;
        self.checkpoint("compaction");
        let _ = self
            .run_hook(
                HookEvent::PostCompact,
                None,
                serde_json::json!({"message_count": self.messages.len()}),
            )
            .await;
        Ok(true)
    }

    pub fn set_provider(&mut self, provider: Arc<dyn Provider>, model: impl Into<String>) {
        self.provider = provider;
        self.model = model.into();
        self.refresh_profile();
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub fn context(&self) -> &ToolContext {
        &self.ctx
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Snapshot the conversation for session switching.
    pub fn export_messages(&self) -> Vec<Message> {
        self.messages.clone()
    }

    /// Replace the conversation (must include a system message).
    pub fn import_messages(&mut self, messages: Vec<Message>) {
        self.install_messages(messages, true);
    }

    /// Replace the conversation without writing a checkpoint.
    ///
    /// Used for deferred hydration: the messages are already on disk, so an
    /// immediate full rewrite would be wasted work.
    pub fn load_history(&mut self, messages: Vec<Message>) {
        self.install_messages(messages, false);
    }

    fn install_messages(&mut self, mut messages: Vec<Message>, checkpoint: bool) {
        if messages.is_empty() {
            self.reset();
            return;
        }
        // A crash can leave an assistant tool call without its observation.
        // Close those calls so the resumed conversation is valid.
        let mut pending: HashMap<String, String> = HashMap::new();
        for message in &messages {
            if message.role == Role::Assistant {
                for call in &message.tool_calls {
                    pending.insert(call.id.clone(), call.name.clone());
                }
            } else if message.role == Role::Tool
                && let Some(id) = &message.tool_call_id
            {
                pending.remove(id);
            }
        }
        for (id, name) in pending {
            messages.push(Message::tool_result(
                id,
                format!(
                    "ERROR: tool '{name}' was interrupted before returning a result;                      re-check the workspace state before retrying."
                ),
            ));
        }
        self.messages = messages;
        if checkpoint {
            self.checkpoint("import");
        }
    }

    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    pub fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        self.base_system_prompt = prompt.into();
        // Manual overrides must not lose the rules for tools that are present.
        let base = apply_tool_conditional_rules(
            &self.base_system_prompt,
            self.registry.get("task").is_some(),
            self.registry.get("ask_user").is_some(),
        );
        self.system_prompt = compose_system_prompt(&base, &self.memory, &self.ctx);
        self.memory_tokens = crate::token::estimate_message_tokens(
            self.provider.name(),
            &self.model,
            &self.memory.render_prompt(),
        );
        self.reset();
    }

    /// Build the prompt for a delegated subagent: base rules plus the role it
    /// was assigned, without the primary-only agents delegation index.
    pub fn set_subagent_system_prompt(&mut self, role: &str) {
        let base = format!("{}\n\n{}", default_system_prompt(&self.ctx.cwd), role);
        self.set_subagent_base_prompt(base);
    }

    /// Full system-prompt override for a subagent. Project memory, skills,
    /// conventions, ADR and the repo map are still composed, but the agents
    /// delegation index is omitted because subagents cannot delegate.
    pub fn set_subagent_prompt_override(&mut self, prompt: impl Into<String>) {
        self.set_subagent_base_prompt(prompt.into());
    }

    fn set_subagent_base_prompt(&mut self, base: String) {
        let base = apply_tool_conditional_rules(
            &base,
            self.registry.get("task").is_some(),
            self.registry.get("ask_user").is_some(),
        );
        self.base_system_prompt = base;
        self.system_prompt =
            compose_system_prompt_with(&self.base_system_prompt, &self.memory, &self.ctx, false);
        append_context_sections(&mut self.system_prompt, &self.ctx.cwd, self.profile);
        self.memory_tokens = crate::token::estimate_message_tokens(
            self.provider.name(),
            &self.model,
            &self.memory.render_prompt(),
        );
        self.reset();
    }

    /// Set the edit policy for a delegated session (plan-style write gating).
    pub fn set_edit_policy(&mut self, deny_edits: bool, write_allow: Vec<String>) {
        self.deny_edits = deny_edits;
        self.write_allow = write_allow;
        // Reinstall the runner so a nested subagent inherits the applied policy
        // instead of the constructor's default (deny_edits = false).
        self.install_subagent();
    }

    /// Re-read instruction files and project rules after `/init` or an edit.
    pub fn reload_memory(&mut self) {
        self.memory = ProjectMemory::load(
            &self.ctx.cwd,
            &self.config.memory,
            self.config.project_trusted,
        );
        self.loaded_rules = self
            .memory
            .always_rules()
            .map(|rule| rule.id.clone())
            .collect();
        self.memory_tokens = crate::token::estimate_message_tokens(
            self.provider.name(),
            &self.model,
            &self.memory.render_prompt(),
        );
        let base = apply_tool_conditional_rules(
            &self.base_system_prompt,
            self.registry.get("task").is_some(),
            self.registry.get("ask_user").is_some(),
        );
        // Subagents omit the primary-only delegation index; reloading memory
        // must not reintroduce it or drop the repo map/conventions/ADR sections.
        self.system_prompt =
            compose_system_prompt_with(&base, &self.memory, &self.ctx, self.depth == 0);
        append_context_sections(&mut self.system_prompt, &self.ctx.cwd, self.profile);
        if let Some(system) = self.messages.first_mut() {
            system.content = Some(self.system_prompt.clone());
        }
    }

    pub fn memory(&self) -> &ProjectMemory {
        &self.memory
    }

    pub fn permissions_summary(&self) -> String {
        self.permissions.rules_summary().join("\n")
    }

    pub fn hooks_summary(&self) -> String {
        self.hooks.summary()
    }

    pub fn commands_summary(&self) -> String {
        self.commands.summary()
    }

    pub fn commands(&self) -> &CommandRegistry {
        &self.commands
    }

    pub fn reload_commands(&mut self) {
        self.commands = CommandRegistry::load(&self.ctx.cwd, self.config.project_trusted);
    }

    pub fn reload_hooks(&mut self) {
        self.hooks = build_hook_engine(&self.config, &self.ctx.cwd, &self.ctx.shell);
    }

    pub fn reload_skills(&mut self) {
        if let Ok(mut skills) = self.ctx.skills.lock() {
            *skills =
                crate::skills::SkillRegistry::load(&self.ctx.cwd, self.config.project_trusted);
        }
        self.recompose_system_prompt();
    }

    pub fn reload_agents(&mut self) {
        if let Ok(mut agents) = self.ctx.agents.lock() {
            *agents =
                crate::agents::AgentRegistry::load(&self.ctx.cwd, self.config.project_trusted);
        }
        self.recompose_system_prompt();
    }

    pub fn skills_summary(&self) -> String {
        self.ctx
            .skills
            .lock()
            .map(|skills| skills.summary())
            .unwrap_or_else(|_| "Skills unavailable.".to_string())
    }

    pub fn lookup_skill(&self, input: &str) -> Option<(crate::skills::Skill, String)> {
        self.ctx.skills.lock().ok().and_then(|skills| {
            skills
                .lookup(input)
                .map(|(skill, args)| (skill.clone(), args))
        })
    }

    pub fn render_skill(&self, skill: &crate::skills::Skill, arguments: &str) -> String {
        self.ctx
            .skills
            .lock()
            .map(|skills| skills.render(skill, arguments))
            .unwrap_or_default()
    }

    pub fn agents_summary(&self) -> String {
        self.ctx
            .agents
            .lock()
            .map(|agents| agents.summary())
            .unwrap_or_else(|_| "Agents unavailable.".to_string())
    }

    fn recompose_system_prompt(&mut self) {
        let base = apply_tool_conditional_rules(
            &self.base_system_prompt,
            self.registry.get("task").is_some(),
            self.registry.get("ask_user").is_some(),
        );
        self.system_prompt = compose_system_prompt(&base, &self.memory, &self.ctx);
        append_context_sections(&mut self.system_prompt, &self.ctx.cwd, self.profile);
        if let Some(system) = self.messages.first_mut() {
            system.content = Some(self.system_prompt.clone());
        }
    }

    /// Fire SessionEnd. Called by front-ends when the session closes.
    pub async fn finish(&mut self) {
        let outcome = self
            .hooks
            .run(
                HookEvent::SessionEnd,
                None,
                serde_json::json!({"cwd": self.ctx.cwd.display().to_string()}),
            )
            .await;
        if let Some(message) = outcome.summary() {
            self.bus.publish(Event::Status(message));
        }
    }

    async fn run_hook(
        &mut self,
        event: HookEvent,
        subject: Option<&str>,
        payload: Value,
    ) -> HookOutcome {
        let outcome = self.hooks.run(event, subject, payload).await;
        if let Some(message) = outcome.summary() {
            self.pending_reminders.push(message);
        }
        if let Some(context) = &outcome.additional_context {
            self.pending_reminders.push(context.clone());
        }
        outcome
    }

    /// Estimated context usage broken down by category.
    pub fn context_usage(&self) -> ContextUsage {
        let provider = self.provider.name();
        let conversation = self
            .messages
            .iter()
            .skip(1)
            .map(|message| {
                message.content.as_ref().map_or(0, |content| {
                    crate::token::estimate_message_tokens(provider, &self.model, content)
                }) + message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        estimate_tokens(&call.name)
                            + crate::token::estimate_message_tokens(
                                provider,
                                &self.model,
                                &call.arguments,
                            )
                    })
                    .sum::<u64>()
            })
            .sum();
        let tools = self
            .registry
            .specs()
            .iter()
            .map(|spec| {
                estimate_tokens(&spec.function.name)
                    + estimate_tokens(&spec.function.description)
                    + estimate_json_tokens(&spec.function.parameters)
            })
            .sum();
        ContextUsage {
            window: crate::token::context_window_with_override(
                provider,
                &self.model,
                self.config.general.context_window,
            ),
            // Count the full composed prompt (base rules, skills, agents, and
            // other sections) but not project memory, which has its own row.
            system: crate::token::estimate_message_tokens(
                provider,
                &self.model,
                &self.system_prompt,
            )
            .saturating_sub(self.memory_tokens),
            memory: self.memory_tokens,
            tools,
            conversation,
        }
    }

    /// Human-readable `/context` report.
    pub fn context_report(&self) -> String {
        let usage = self.context_usage();
        let rows = [
            ("system prompt", usage.system),
            ("project memory", usage.memory),
            ("tool schemas", usage.tools),
            ("conversation", usage.conversation),
        ];
        let width = 24usize;
        let filled = (usage.fraction() * width as f64).round() as usize;
        let bar = format!(
            "[{}{}] {}",
            "█".repeat(filled.min(width)),
            "·".repeat(width.saturating_sub(filled)),
            crate::token::format_meter(&usage)
        );
        let mut lines = vec![bar, format!("model: {}", self.model)];
        let max_output =
            crate::model_catalog::max_output_for(Some(self.provider.name()), &self.model);
        let source = if self.config.general.context_window > 0 {
            "config override"
        } else if crate::model_catalog::lookup_for(Some(self.provider.name()), &self.model)
            .is_some()
        {
            "catalog"
        } else {
            "fallback"
        };
        lines.push(format!(
            "  context: {} ({source}){}",
            crate::token::format_tokens(usage.window),
            max_output
                .map(|tokens| format!(" · max output {}", crate::token::format_tokens(tokens)))
                .unwrap_or_default()
        ));
        for (label, tokens) in rows {
            lines.push(format!(
                "  {label:<16} {:>8} tokens",
                crate::token::format_tokens(tokens)
            ));
        }
        lines.join("\n")
    }

    /// Stable JSON payload for external status-line commands and the built-in
    /// status segments.
    pub fn status_line_payload(&self) -> Value {
        let usage = self.context_usage();
        let (branch, repo_root) = crate::status_line::git_info(&self.ctx.cwd);
        serde_json::json!({
            "cwd": self.ctx.cwd.display().to_string(),
            "session_id": self.ctx.session_id,
            "mode": self.approval_mode().to_string(),
            "plan_state": self.plan_state.as_str(),
            "agent": self.active_agent().unwrap_or("build"),
            "model": {
                "id": self.model,
                "display_name": self.model,
            },
            "workspace": {
                "branch": branch,
                "repo_root": repo_root,
                "worktree": self.ctx.cwd.display().to_string(),
            },
            "cost": {
                "total_cost_usd": self.cost_usd(),
                "total_duration_ms": self.created_at.elapsed().as_millis() as u64,
            },
            "context_window": {
                "context_window_size": usage.window,
                "context_tokens": usage.total(),
                "used_percentage": usage.percent(),
                "session_usage": {
                    "input_tokens": self.total_prompt_tokens,
                    "output_tokens": self.total_completion_tokens,
                    "cache_read_tokens": self.total_cache_read_tokens,
                    "cache_write_tokens": self.total_cache_write_tokens,
                }
            },
            "turn": {
                "started_at_ms": self.turn_started_at.map(|started| started.elapsed().as_millis() as u64).unwrap_or(0),
                "elapsed_ms": self.turn_started_at.map(|started| started.elapsed().as_millis() as u64).unwrap_or(0),
            },
            "agents": { "running": 0, "total": 0 },
            "trigger": "state",
        })
    }

    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.permissions.mode()
    }

    pub fn set_approval_mode(&mut self, mode: ApprovalMode) {
        if mode == ApprovalMode::BypassPermissions && self.config.managed.disable_bypass_permissions
        {
            self.pending_reminders.push(
                "Bypass permissions is disabled by enterprise managed policy; keeping the current mode."
                    .to_string(),
            );
            return;
        }
        let previous = self.permissions.mode();
        self.permissions.set_mode(mode);
        if previous != mode {
            self.pending_reminders.push(format!(
                "The approval mode changed from {previous} to {mode}. Follow the new mode's restrictions."
            ));
            self.bus
                .publish(Event::Status(format!("approval mode: {mode}")));
        }
    }

    pub fn set_approver(&mut self, approver: Arc<dyn Approver>) {
        self.approver = approver;
    }

    /// Install the interactive `ask_user` question channel.
    pub fn set_asker(&mut self, asker: Arc<dyn crate::approval::Asker>) {
        self.ctx.asker = Some(asker);
    }

    /// Tool invocations recorded during the current turn.
    pub fn tool_results(&self) -> &[ToolRunRecord] {
        &self.tool_results
    }

    /// Undo the most recent turn's file mutations (the `/rewind` handler).
    /// Returns a summary line, or `None` when there is nothing to undo.
    pub fn rewind_files(&mut self) -> Result<Option<String>> {
        self.undo_files(1)
    }

    /// Undo up to `count` turns of file mutations.
    pub fn undo_files(&mut self, count: usize) -> Result<Option<String>> {
        let Some(paths) = crate::tools::file_history::undo_files(&self.ctx.history, count)? else {
            return Ok(None);
        };
        self.finish_restore(&paths)
    }

    /// Redo the most recently undone turn.
    pub fn redo_files(&mut self) -> Result<Option<String>> {
        let Some(paths) = crate::tools::file_history::redo_files(&self.ctx.history)? else {
            return Ok(None);
        };
        self.finish_restore(&paths)
    }

    fn finish_restore(&mut self, paths: &[std::path::PathBuf]) -> Result<Option<String>> {
        // Drop read-cache entries for restored files so a follow-up edit
        // requires a fresh read (same rule as any stale edit).
        {
            let mut files = self
                .ctx
                .files
                .lock()
                .map_err(|_| anyhow::anyhow!("file state lock poisoned"))?;
            for path in paths {
                FileStateCache::remove(&mut files, path);
            }
        }
        let summary = paths
            .iter()
            .map(|path| self.ctx.display(path))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(Some(summary))
    }

    pub fn set_interrupt_token(&mut self, token: Arc<AtomicBool>) {
        self.interrupt = token;
    }

    /// Facts that must survive compaction: todos, changed files, verify.
    pub fn pinned_context(&self) -> Option<String> {
        let mut lines = Vec::new();
        if let Ok(todos) = self.ctx.todos.lock()
            && !todos.is_empty()
        {
            lines.push(format!(
                "Todos:\n{}",
                crate::tools::todo::render_list(&todos)
            ));
        }
        if !self.changed_files.is_empty() {
            let mut files: Vec<&String> = self.changed_files.iter().collect();
            files.sort();
            lines.push(format!(
                "Files changed this session: {}",
                files
                    .into_iter()
                    .take(40)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(verify) = &self.last_verify {
            lines.push(format!(
                "Last verification: `{}` {}",
                verify.command,
                if verify.success { "passed" } else { "FAILED" }
            ));
            if !verify.success && !verify.detail.trim().is_empty() {
                lines.push(truncate_middle(&verify.detail, 800));
            }
        }
        if let Some(path) = &self.plan_path {
            lines.push(format!("Plan state: {} ({path})", self.plan_state.as_str()));
            if let Ok(resolved) = self.ctx.resolve(path)
                && let Ok(content) = std::fs::read_to_string(resolved)
            {
                lines.push(format!(
                    "Plan excerpt:\n{}",
                    truncate_middle(content.trim(), 4_000)
                ));
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n\n"))
    }

    pub fn set_max_budget(&mut self, budget: Option<f64>) {
        self.max_budget_usd = budget;
    }

    pub fn budget_exceeded(&self) -> bool {
        self.budget_exceeded
    }

    pub fn step_limit_reached(&self) -> bool {
        self.step_limit_reached
    }

    pub fn total_prompt_tokens(&self) -> u64 {
        self.total_prompt_tokens
    }

    pub fn total_completion_tokens(&self) -> u64 {
        self.total_completion_tokens
    }

    pub fn total_cache_read_tokens(&self) -> u64 {
        self.total_cache_read_tokens
    }

    pub fn total_cache_write_tokens(&self) -> u64 {
        self.total_cache_write_tokens
    }

    pub fn cost_usd(&self) -> f64 {
        let usage = crate::model_catalog::TokenUsage {
            input: self.total_prompt_tokens,
            output: self.total_completion_tokens,
            cache_read: self.total_cache_read_tokens,
            cache_write: self.total_cache_write_tokens,
        };
        let mut cost = crate::model_catalog::estimate_cost_for(
            Some(self.provider.name()),
            &self.model,
            usage,
            self.config.general.input_cost_per_mtok,
            self.config.general.output_cost_per_mtok,
        );
        if cost == 0.0 && self.max_budget_usd.is_some() {
            // A budget without configured pricing still needs a conservative
            // estimate so the cap is meaningful.
            cost = self.total_prompt_tokens as f64 / 1_000_000.0 * 3.0
                + self.total_completion_tokens as f64 / 1_000_000.0 * 15.0;
        }
        cost
    }

    /// `$3.00/M in · $15.00/M out · $0.30/M cache read` for `/cost`.
    pub fn pricing_summary(&self) -> String {
        crate::model_catalog::format_pricing_for(
            Some(self.provider.name()),
            &self.model,
            self.config.general.input_cost_per_mtok,
            self.config.general.output_cost_per_mtok,
        )
    }

    fn record_usage(&mut self, usage: Usage) {
        self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(usage.prompt_tokens);
        self.total_completion_tokens = self
            .total_completion_tokens
            .saturating_add(usage.completion_tokens);
        self.total_cache_read_tokens = self
            .total_cache_read_tokens
            .saturating_add(usage.cache_read_tokens);
        self.total_cache_write_tokens = self
            .total_cache_write_tokens
            .saturating_add(usage.cache_write_tokens);
        if let Some(budget) = self.max_budget_usd
            && budget > 0.0
            && self.cost_usd() >= budget
        {
            self.budget_exceeded = true;
        }
    }

    fn otel_attributes(&self, extra: Vec<(&str, String)>) -> Vec<(String, String)> {
        let mut attributes = vec![
            ("session.id".to_string(), self.ctx.session_id.clone()),
            ("model".to_string(), self.model.clone()),
            ("provider".to_string(), self.provider.name().to_string()),
        ];
        attributes.extend(
            extra
                .into_iter()
                .map(|(key, value)| (key.to_string(), value)),
        );
        attributes
    }

    fn record_usage_event(&self, usage: Usage, kind: &str, duration_ms: u128, tool_calls: usize) {
        let cost = crate::model_catalog::estimate_cost_for(
            Some(self.provider.name()),
            &self.model,
            crate::model_catalog::TokenUsage {
                input: usage.prompt_tokens,
                output: usage.completion_tokens,
                cache_read: usage.cache_read_tokens,
                cache_write: usage.cache_write_tokens,
            },
            self.config.general.input_cost_per_mtok,
            self.config.general.output_cost_per_mtok,
        );
        if let Some(otel) = &self.otel {
            let attributes = self.otel_attributes(vec![("kind", kind.to_string())]);
            otel.record_metric(
                "palicode.tokens.input",
                crate::otel::MetricValue::Int(usage.prompt_tokens as i64),
                "1",
                attributes.clone(),
            );
            otel.record_metric(
                "palicode.tokens.output",
                crate::otel::MetricValue::Int(usage.completion_tokens as i64),
                "1",
                attributes.clone(),
            );
            otel.record_metric(
                "palicode.tokens.cache_read",
                crate::otel::MetricValue::Int(usage.cache_read_tokens as i64),
                "1",
                attributes.clone(),
            );
            otel.record_metric(
                "palicode.tokens.cache_write",
                crate::otel::MetricValue::Int(usage.cache_write_tokens as i64),
                "1",
                attributes.clone(),
            );
            otel.record_metric(
                "palicode.cost.usd",
                crate::otel::MetricValue::Double(cost),
                "USD",
                attributes.clone(),
            );
            otel.record_metric(
                "palicode.turn.duration",
                crate::otel::MetricValue::Int(i64::try_from(duration_ms).unwrap_or(i64::MAX)),
                "ms",
                attributes,
            );
        }
        let Some(store) = &self.telemetry_store else {
            return;
        };
        let event = crate::state::UsageEvent {
            session_id: self.ctx.session_id.clone(),
            turn: self.turn_index,
            kind: kind.to_string(),
            provider: self.provider.name().to_string(),
            model: self.model.clone(),
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cost_usd: cost,
            duration_ms: u64::try_from(duration_ms).unwrap_or(u64::MAX),
            tool_calls: tool_calls as u64,
        };
        if let Err(err) = store.record_usage_event(&event) {
            tracing::debug!(error = %err, "cannot record usage event");
        }
    }

    fn record_tool_event(
        &self,
        call: &ToolCall,
        success: bool,
        bytes: usize,
        duration_ms: u128,
        error: Option<&str>,
    ) {
        let error_class = if success {
            None
        } else {
            Some(classify_tool_error(error.unwrap_or_default()))
        };
        if let Some(otel) = &self.otel {
            let attributes = self.otel_attributes(vec![
                ("tool", call.name.clone()),
                ("success", success.to_string()),
            ]);
            otel.record_metric(
                "palicode.tool.calls",
                crate::otel::MetricValue::Int(1),
                "1",
                attributes.clone(),
            );
            otel.record_metric(
                "palicode.tool.duration",
                crate::otel::MetricValue::Int(i64::try_from(duration_ms).unwrap_or(i64::MAX)),
                "ms",
                attributes.clone(),
            );
            if !success {
                let mut failure_attributes = attributes;
                if let Some(class) = &error_class {
                    failure_attributes.push(("error.class".to_string(), class.clone()));
                }
                if let Some(detail) = error.and_then(|error| otel.tool_detail(error)) {
                    failure_attributes.push(("error.detail".to_string(), detail));
                }
                otel.record_log(17, "tool.failed", failure_attributes);
            }
        }
        let Some(store) = &self.telemetry_store else {
            return;
        };
        let event = crate::state::ToolEvent {
            session_id: self.ctx.session_id.clone(),
            turn: self.turn_index,
            tool: call.name.clone(),
            duration_ms: u64::try_from(duration_ms).unwrap_or(u64::MAX),
            success,
            error_class,
            output_bytes: bytes as u64,
        };
        if let Err(err) = store.record_tool_event(&event) {
            tracing::debug!(error = %err, "cannot record tool event");
        }
    }

    fn record_permission_event(&self, tool: &str, args: &Value, decision: &Decision) {
        let (decision, source) = match decision {
            Decision::Allow => ("allow", "engine"),
            Decision::Ask(_) => ("ask", "engine"),
            Decision::Deny(reason) if reason.starts_with("denied by permission rule") => {
                ("deny", "policy")
            }
            Decision::Deny(reason) if reason.starts_with("built-in safety") => ("deny", "builtin"),
            Decision::Deny(_) => ("deny", "mode"),
        };
        if let Some(otel) = &self.otel {
            otel.record_metric(
                "palicode.permission.decisions",
                crate::otel::MetricValue::Int(1),
                "1",
                self.otel_attributes(vec![
                    ("tool", tool.to_string()),
                    ("decision", decision.to_string()),
                    ("source", source.to_string()),
                    ("mode", self.approval_mode().to_string()),
                ]),
            );
        }
        let Some(store) = &self.telemetry_store else {
            return;
        };
        let event = crate::state::PermissionEvent {
            session_id: self.ctx.session_id.clone(),
            tool: tool.to_string(),
            subject: crate::util::text::one_line(&args.to_string(), 200),
            decision: decision.to_string(),
            source: source.to_string(),
            mode: self.approval_mode().to_string(),
        };
        if let Err(err) = store.record_permission_event(&event) {
            tracing::debug!(error = %err, "cannot record permission event");
        }
    }

    pub fn set_session_id(&mut self, id: impl Into<String>) {
        self.ctx.set_session_id(id);
    }

    /// Attach a durable analytics sink. Existing sessions keep working with
    /// `None`, which makes tests and embedding cheap.
    pub fn set_telemetry_store(&mut self, store: crate::state::StateStore) {
        self.telemetry_store = Some(store);
        self.load_permission_grants();
    }

    /// Reload project-scoped saved grants from SQLite.
    pub fn load_permission_grants(&mut self) {
        let Some(store) = &self.telemetry_store else {
            return;
        };
        let project = self
            .ctx
            .cwd
            .canonicalize()
            .unwrap_or_else(|_| self.ctx.cwd.clone())
            .display()
            .to_string();
        let Ok(rows) = store.permission_grants(&project) else {
            return;
        };
        let rules: Vec<crate::config::PolicyRule> = rows
            .into_iter()
            .filter_map(|(action, resource, effect)| {
                let effect = match effect.as_str() {
                    "allow" => crate::config::PermissionAction::Allow,
                    "ask" => crate::config::PermissionAction::Ask,
                    "deny" => crate::config::PermissionAction::Deny,
                    _ => return None,
                };
                Some(crate::config::PolicyRule {
                    action,
                    resource,
                    effect,
                })
            })
            .collect();
        self.permissions.set_grants(rules);
    }

    pub fn telemetry_store(&self) -> Option<&crate::state::StateStore> {
        self.telemetry_store.as_ref()
    }

    /// Clear conversation history but keep the current system prompt.
    pub fn reset(&mut self) {
        self.messages = vec![Message::system(self.system_prompt.clone())];
        self.checkpoint("reset");
    }

    /// Run a skill either inline (with its one-turn tool/model policy) or in a
    /// forked subagent.
    pub async fn run_skill(
        &mut self,
        skill: crate::skills::Skill,
        arguments: &str,
        emit: EventSink<'_>,
    ) -> Result<TurnResult> {
        let prompt = self.render_skill(&skill, arguments);
        if skill.context == crate::skills::SkillContext::Fork {
            let runner = self
                .ctx
                .subagent
                .as_ref()
                .context("fork skills need subagents, which are unavailable")?
                .clone();
            let prompt_for_history = prompt.clone();
            let output = runner
                .run(crate::tools::task::SubagentRequest {
                    description: format!("skill:{}", skill.name),
                    prompt,
                    model: skill.model.clone(),
                    allowed_tools: skill.allowed_tools.clone(),
                    system_prompt: Some(
                        "You are a focused subagent executing a reusable skill. Follow the skill instructions exactly. Work only in the workspace, verify changes, and return a concise report.".to_string(),
                    ),
                    ..Default::default()
                })
                .await?;
            self.messages.push(Message::user(prompt_for_history));
            self.messages
                .push(Message::assistant(Some(output.summary.clone()), Vec::new()));
            dispatch(
                &self.bus,
                &mut *emit,
                AgentEvent::TextDelta(output.summary.clone()),
            );
            return Ok(TurnResult {
                text: output.summary,
                steps: output.steps,
                tool_calls: output.tool_calls,
                stop_reason: StopReason::Completed,
            });
        }
        self.run_turn_with(
            &prompt,
            TurnOptions {
                allowed_tools: skill.allowed_tools,
                model: skill.model,
                ..TurnOptions::default()
            },
            emit,
        )
        .await
    }

    /// Run one user turn with default options.
    pub async fn run_turn(&mut self, input: &str, emit: EventSink<'_>) -> Result<TurnResult> {
        self.run_turn_with(input, TurnOptions::default(), emit)
            .await
    }

    /// Run one user turn, executing any tool calls the model requests.
    pub async fn run_turn_with(
        &mut self,
        input: &str,
        options: TurnOptions,
        emit: EventSink<'_>,
    ) -> Result<TurnResult> {
        self.stop_continuations = 0;
        self.active_skill = None;
        self.step_limit_reached = false;
        self.budget_exceeded = false;
        self.turn_index = self.turn_index.saturating_add(1);
        self.turn_started_at = Some(Instant::now());
        if let Some(otel) = &self.otel {
            let mut attributes = self.otel_attributes(vec![
                ("turn", self.turn_index.to_string()),
                ("agent", self.active_agent().unwrap_or("build").to_string()),
            ]);
            if let Some(prompt) = otel.user_prompt(input) {
                attributes.push(("user.prompt".to_string(), prompt));
            }
            otel.record_log(9, "turn.start", attributes);
        }
        self.progress = TurnProgress::default();
        self.truncation_continuations = 0;
        self.length_retries = 0;
        self.interrupt.store(false, Ordering::SeqCst);
        self.tool_results.clear();
        self.failure_counts.clear();
        self.loop_detections = 0;
        self.turn_diffs.clear();
        self.critiques = 0;
        self.scope_files = options.scope_files.clone();
        self.scope_warned.clear();
        self.turn_files.clear();
        // Begin a file-history turn so /rewind can restore mutations.
        if let Ok(mut history) = self.ctx.history.lock() {
            history.begin_turn();
        }
        if !self.started {
            self.started = true;
            let _ = self
                .run_hook(
                    HookEvent::SessionStart,
                    None,
                    serde_json::json!({"cwd": self.ctx.cwd.display().to_string()}),
                )
                .await;
        }
        let submit = self
            .run_hook(
                HookEvent::UserPromptSubmit,
                None,
                serde_json::json!({"prompt": input}),
            )
            .await;
        if submit.blocked {
            bail!(
                "blocked by UserPromptSubmit hook: {}",
                submit
                    .reason
                    .unwrap_or_else(|| "no reason given".to_string())
            );
        }
        if let Some(step) = options.plan_step {
            self.pending_reminders.push(format!(
                "Plan step {step} is active. Complete only this step, then report the result."
            ));
        }
        self.messages.push(Message::user(input));
        if looks_like_question(input) {
            self.pending_reminders.push(
                "This looks like a question or explanation request. Answer it directly and concisely; use tools only if the answer depends on this repository or fresh external information."
                    .to_string(),
            );
        }
        if let Ok(skills) = self.ctx.skills.lock() {
            let suggestions: Vec<(String, String)> = skills
                .suggest(input, 2)
                .into_iter()
                .map(|skill| (skill.name.clone(), skill.description.clone()))
                .collect();
            drop(skills);
            for (name, description) in suggestions {
                self.pending_reminders.push(format!(
                    "Relevant skill '{name}': {description}. Use the skill tool if it fits the task."
                ));
            }
        }
        if self.config.retrieval.enabled
            && self.config.retrieval.auto
            && self.profile != ModelProfile::Full
            && !input.trim_start().starts_with('/')
            && let Ok(hits) = crate::context::semantic::search(
                &self.ctx.cwd,
                &self.config.semantic,
                &self.config.retrieval,
                input,
            )
            .await
            && !hits.is_empty()
        {
            self.pending_reminders.push(format!(
                "Potentially relevant code for this request:\n{}",
                crate::context::semantic::render_hits(&hits)
            ));
        }
        self.checkpoint("turn_start");
        self.bus.publish(Event::Status("thinking".to_string()));

        let turn_started = Instant::now();
        let turn_tokens_start = self.total_prompt_tokens + self.total_completion_tokens;
        let mut result = TurnResult::default();
        let mut compacted_this_turn = false;
        let mut proactive_compactions = 0usize;
        let mut auto_verify_runs = 0usize;
        let mut last_verify_failure: Option<String> = None;
        let mut step = 0usize;
        #[allow(unused_assignments)]
        let mut stop_reason = StopReason::Completed;
        'turn: loop {
            step += 1;
            result.steps = step;
            if self.max_steps > 0 && step > self.max_steps {
                stop_reason = StopReason::StepCap;
                break 'turn;
            }
            if self.config.general.max_turn_seconds > 0
                && turn_started.elapsed().as_secs() >= self.config.general.max_turn_seconds
            {
                stop_reason = StopReason::TimeCap;
                break 'turn;
            }
            let turn_tokens = (self.total_prompt_tokens + self.total_completion_tokens)
                .saturating_sub(turn_tokens_start);
            if self.config.general.max_turn_tokens > 0
                && turn_tokens >= self.config.general.max_turn_tokens
            {
                stop_reason = StopReason::TokenCap;
                break 'turn;
            }
            // Proactive compaction: free context before the next request
            // instead of waiting for a provider overflow error. Bounded per
            // turn so repeated large tool outputs cannot loop compacting.
            if proactive_compactions < 2
                && let Ok(true) = self.maybe_compact().await
            {
                proactive_compactions += 1;
                self.bus
                    .publish(Event::Status("context compacted".to_string()));
            }
            let response_started = Instant::now();
            let (response, text_streamed) = loop {
                if self.interrupt.load(Ordering::SeqCst) {
                    self.bus.publish(Event::Status("interrupted".to_string()));
                    bail!("interrupted by user");
                }
                self.inject_reminders();
                let model = self
                    .active_skill
                    .as_ref()
                    .and_then(|skill| skill.model.clone())
                    .or_else(|| options.model.clone())
                    .unwrap_or_else(|| self.model.clone());
                let request = ChatRequest {
                    model,
                    messages: self.messages.clone(),
                    tools: self.registry.specs(),
                    temperature: None,
                    max_tokens: self.output_token_limit(),
                    effort: self.effort.clone(),
                    prompt_cache: self.config.general.prompt_cache,
                };
                match self.stream_response(request, emit).await {
                    Ok(value) => break value,
                    Err(err) if !compacted_this_turn && is_context_overflow(&err) => {
                        compacted_this_turn = true;
                        self.bus
                            .publish(Event::Status("context window full; compacting".to_string()));
                        if let Err(compact_err) = self
                            .force_compact(Some(
                                "The provider reported that the context window was exhausted. Keep the active task, decisions, files touched, and next steps.",
                            ))
                            .await
                        {
                            self.bus
                                .publish(Event::Error(format!("{compact_err:#}")));
                            return Err(err);
                        }
                        continue;
                    }
                    Err(err) => {
                        self.bus.publish(Event::Error(format!("{err:#}")));
                        return Err(err);
                    }
                }
            };
            let duration_ms = response_started.elapsed().as_millis();
            if let Some(usage) = response.usage {
                self.record_usage(usage);
                self.record_usage_event(usage, "turn", duration_ms, response.tool_calls.len());
                dispatch(&self.bus, &mut *emit, AgentEvent::Usage(usage));
                if self.budget_exceeded {
                    stop_reason = StopReason::TokenCap;
                    break 'turn;
                }
            }

            if !response.content.is_empty() {
                if !text_streamed {
                    // E.g. a thinking model that returned the answer only in
                    // the reasoning channel; surface the recovered text.
                    dispatch(
                        &self.bus,
                        &mut *emit,
                        AgentEvent::TextDelta(response.content.clone()),
                    );
                }
                result.text = response.content.clone();
            }
            if text_streamed || !response.content.trim().is_empty() {
                let provider_tokens = response
                    .usage
                    .map(|usage| usage.completion_tokens)
                    .filter(|tokens| *tokens > 0);
                let estimated = provider_tokens.is_none();
                let completion_tokens = provider_tokens.unwrap_or_else(|| {
                    crate::token::estimate_tokens_for(
                        self.provider.name(),
                        &self.model,
                        &response.content,
                    )
                });
                dispatch(
                    &self.bus,
                    &mut *emit,
                    AgentEvent::ResponseStats {
                        duration_ms,
                        completion_tokens,
                        estimated,
                        model: format!("{}/{}", self.provider.name(), self.model),
                    },
                );
            }
            debug!(
                finish_reason = ?response.finish_reason,
                tool_calls = response.tool_calls.len(),
                "model response complete"
            );
            let finish_reason = response.finish_reason.clone();
            let had_content = !response.content.trim().is_empty();
            let calls = response.tool_calls.clone();
            dispatch(&self.bus, &mut *emit, AgentEvent::AssistantMessage);

            let content = if response.content.is_empty() {
                None
            } else {
                Some(response.content)
            };
            self.messages
                .push(Message::assistant(content, calls.clone()));
            self.checkpoint("assistant");

            if calls.is_empty() {
                if finish_reason.as_deref() == Some("length") {
                    if !had_content && self.length_retries == 0 {
                        self.length_retries += 1;
                        self.drop_empty_assistant_tail();
                        self.messages.push(Message::user(
                            "<system-reminder>The previous response was cut off while reasoning. \
                             Return the final answer in the content channel now. Do not return only \
                             reasoning.</system-reminder>",
                        ));
                        continue 'turn;
                    }
                    if had_content && self.truncation_continuations == 0 {
                        self.truncation_continuations += 1;
                        self.messages.push(Message::user(
                            "<system-reminder>Your previous answer was cut off by the output limit. \
                             Continue exactly where you left off; do not repeat text.</system-reminder>",
                        ));
                        continue 'turn;
                    }
                    stop_reason = StopReason::Truncated;
                    break 'turn;
                }
                let stop = self
                    .run_hook(
                        HookEvent::Stop,
                        None,
                        serde_json::json!({"last_message": result.text}),
                    )
                    .await;
                if stop.blocked && self.stop_continuations < 2 {
                    self.stop_continuations += 1;
                    let reason = stop
                        .reason
                        .unwrap_or_else(|| "Stop hook requested continuation".to_string());
                    self.messages.push(Message::user(format!(
                        "<system-reminder>\nA Stop hook requested another pass: {reason}\n</system-reminder>"
                    )));
                    continue 'turn;
                }
                if self.profile != ModelProfile::Full && self.stop_continuations < 2 {
                    let mut reminders = Vec::new();
                    let pending = self.pending_todos();
                    if !pending.is_empty() {
                        reminders.push(format!(
                            "You still have unfinished todos:\n- {}",
                            pending.join("\n- ")
                        ));
                    }
                    if let Some(detail) = last_verify_failure.take() {
                        reminders.push(format!(
                            "The last verification failed and has not been fixed:\n{detail}"
                        ));
                    }
                    if !reminders.is_empty() {
                        self.stop_continuations += 1;
                        self.messages.push(Message::user(format!(
                            "<system-reminder>\n{}\n</system-reminder>",
                            reminders.join("\n\n")
                        )));
                        continue 'turn;
                    }
                }
                if self.config.general.self_critique
                    && self.profile != ModelProfile::Full
                    && self.critiques == 0
                    && !self.turn_diffs.is_empty()
                    && self.stop_continuations < 2
                {
                    self.critiques += 1;
                    dispatch(
                        &self.bus,
                        &mut *emit,
                        AgentEvent::Status("reviewing the diff…".to_string()),
                    );
                    match self.critique_turn().await {
                        Ok(issues) if !issues.trim().is_empty() => {
                            self.stop_continuations += 1;
                            self.messages.push(Message::user(format!(
                                "<system-reminder>\nSelf-review found issues in your changes:\n{}\nFix them before finishing.\n</system-reminder>",
                                issues.trim()
                            )));
                            continue 'turn;
                        }
                        Ok(_) => {
                            dispatch(
                                &self.bus,
                                &mut *emit,
                                AgentEvent::Status("self-review: no issues".to_string()),
                            );
                        }
                        Err(err) => {
                            debug!(error = %err, "self-review failed");
                        }
                    }
                }
                // A background subagent finished while the model was idle.
                // Surface its result now instead of waiting for the next user
                // prompt, mirroring how background results wake the parent.
                if self.stop_continuations < 2
                    && let Some(notifications) = self.take_subagent_notifications()
                {
                    self.stop_continuations += 1;
                    self.pending_reminders.extend(notifications);
                    self.pending_reminders.push(
                        "Act on the background-agent results above now, or summarize them; \
                         the turn continues so you can respond without a new prompt."
                            .to_string(),
                    );
                    self.inject_reminders();
                    continue 'turn;
                }
                if !had_content {
                    self.drop_empty_assistant_tail();
                    stop_reason = StopReason::EmptyResponse;
                    break 'turn;
                }
                self.checkpoint("turn_end");
                self.bus.publish(Event::Status("idle".to_string()));
                result.stop_reason = StopReason::Completed;
                return Ok(result);
            }

            // Two-phase execution: authorize and hook every call in order
            // (interactive prompts stay sequential), then run adjacent
            // concurrency-safe reads in parallel and record results in order.
            let mut prepared_calls: Vec<Prepared> = Vec::with_capacity(calls.len());
            for call in calls {
                if self.interrupt.load(Ordering::SeqCst) {
                    self.bus.publish(Event::Status("interrupted".to_string()));
                    bail!("interrupted by user");
                }
                result.tool_calls += 1;
                prepared_calls.push(
                    self.prepare_tool_call(
                        call,
                        options.plan_step,
                        &options.allowed_tools,
                        &mut *emit,
                    )
                    .await,
                );
            }

            let mut index = 0;
            let results_before = self.tool_results.len();
            while index < prepared_calls.len() {
                match prepared_calls[index].clone() {
                    Prepared::Finished {
                        call,
                        output,
                        duration_ms,
                        repeated,
                    } => {
                        let observation = self.finish_observation(
                            call,
                            output,
                            duration_ms,
                            repeated,
                            &mut *emit,
                        );
                        self.record_observation(observation);
                        index += 1;
                    }
                    Prepared::Ready(ready) => {
                        if ready.pre_error.is_none()
                            && let Some(error) = self.loop_guard(&ready.call)
                        {
                            self.loop_detections += 1;
                            let observation =
                                self.finish_ready(ready, Err(error), &mut *emit).await;
                            self.record_observation(observation);
                            index += 1;
                            if self.loop_detections >= 3 {
                                stop_reason = StopReason::NoProgress;
                                break 'turn;
                            }
                            continue;
                        }
                        if ready.is_pre_failed() || !self.tool_is_concurrency_safe(&ready.call.name)
                        {
                            let result = if let Some(error) = ready.pre_error.clone() {
                                Err(error)
                            } else {
                                let name = ready.call.name.clone();
                                let args = ready.args.clone();
                                let call_ctx = self.context_for_call(&ready.call.id);
                                self.registry
                                    .execute(&name, args, &call_ctx)
                                    .await
                                    .map_err(|err| format!("{err:#}"))
                            };
                            let observation = self.finish_ready(ready, result, &mut *emit).await;
                            self.record_observation(observation);
                            index += 1;
                            continue;
                        }

                        // Gather the longest run of safe, ready calls.
                        let mut end = index;
                        while end < prepared_calls.len() {
                            match &prepared_calls[end] {
                                Prepared::Ready(ready)
                                    if !ready.is_pre_failed()
                                        && self.tool_is_concurrency_safe(&ready.call.name) =>
                                {
                                    end += 1;
                                }
                                _ => break,
                            }
                        }
                        let batch: Vec<PreparedToolCall> = prepared_calls[index..end]
                            .iter()
                            .filter_map(|prepared| match prepared {
                                Prepared::Ready(ready) => Some(ready.clone()),
                                Prepared::Finished { .. } => None,
                            })
                            .collect();

                        let registry = &self.registry;
                        let futures = batch.iter().map(|ready| {
                            let name = ready.call.name.clone();
                            let args = ready.args.clone();
                            let ctx = self.context_for_call(&ready.call.id);
                            async move {
                                registry
                                    .execute(&name, args, &ctx)
                                    .await
                                    .map_err(|err| format!("{err:#}"))
                            }
                        });
                        let results = futures_util::future::join_all(futures).await;
                        for (ready, result) in batch.into_iter().zip(results) {
                            let observation = self.finish_ready(ready, result, &mut *emit).await;
                            self.record_observation(observation);
                        }
                        index = end;
                    }
                }
            }

            if self.plan_submitted_turn {
                self.plan_submitted_turn = false;
                stop_reason = StopReason::Completed;
                break 'turn;
            }
            if self.max_tool_calls > 0 && self.progress.tool_calls >= self.max_tool_calls {
                stop_reason = StopReason::ToolCap;
                break 'turn;
            }
            if self.no_progress_stop > 0
                && self.progress.consecutive_unproductive >= self.no_progress_stop
            {
                stop_reason = StopReason::NoProgress;
                break 'turn;
            }

            // Small models get a deterministic verification pass after edits
            // instead of relying on them to remember to test.
            let batch_mutated = self.tool_results[results_before..]
                .iter()
                .any(|record| !record.is_error && is_mutation_tool(&record.name));
            if batch_mutated
                && self.config.general.auto_verify
                && auto_verify_runs < 3
                && let Some(command) = self.verify_command.clone()
            {
                auto_verify_runs += 1;
                let verify_command = if self.config.general.verify_impacted {
                    let changed: Vec<String> = self.turn_files.iter().cloned().collect();
                    crate::context::test_impact::narrow_verify_command(
                        &self.ctx.cwd,
                        &command,
                        &changed,
                    )
                    .unwrap_or_else(|| command.clone())
                } else {
                    command.clone()
                };
                dispatch(
                    &self.bus,
                    &mut *emit,
                    AgentEvent::Status(format!("▶ verifying: {verify_command}")),
                );
                match self.run_verification(&verify_command).await {
                    Ok(outcome) if outcome.success => {
                        self.last_verify = Some(outcome.clone());
                        last_verify_failure = None;
                        self.pending_reminders.push(format!(
                            "Automatic verification `{command}` passed after your edits."
                        ));
                        dispatch(
                            &self.bus,
                            &mut *emit,
                            AgentEvent::Status("✓ verification passed".to_string()),
                        );
                    }
                    Ok(outcome) => {
                        let detail = if outcome.detail.trim().is_empty() {
                            "(no output)".to_string()
                        } else {
                            outcome.detail.clone()
                        };
                        self.last_verify = Some(outcome);
                        last_verify_failure = Some(detail.clone());
                        self.pending_reminders.push(format!(
                            "Automatic verification `{command}` FAILED after your edits:\n{detail}\nFix the failures before continuing."
                        ));
                        dispatch(
                            &self.bus,
                            &mut *emit,
                            AgentEvent::Status(
                                "✗ verification failed; feeding the output back".to_string(),
                            ),
                        );
                    }
                    Err(err) => {
                        self.pending_reminders.push(format!(
                            "Automatic verification `{command}` could not run: {err:#}"
                        ));
                    }
                }
            }
        }

        let reason = stop_reason;
        if matches!(
            reason,
            StopReason::StepCap | StopReason::TimeCap | StopReason::TokenCap | StopReason::ToolCap
        ) {
            self.step_limit_reached = true;
        }
        self.final_answer(&mut result, reason, &mut *emit).await?;
        Ok(result)
    }

    /// One final, tool-free request so every turn ends with a visible answer.
    async fn final_answer(
        &mut self,
        result: &mut TurnResult,
        reason: StopReason,
        emit: EventSink<'_>,
    ) -> Result<()> {
        if !reason.is_partial() {
            return Ok(());
        }
        self.bus
            .publish(Event::Status("writing final answer".to_string()));
        dispatch(
            &self.bus,
            &mut *emit,
            AgentEvent::Status("writing final answer…".to_string()),
        );
        let mut messages = self.messages.clone();
        messages.push(Message::user(format!(
            "<system-reminder>\nFinal answer required. Do not call tools.\n{}\nAnswer the user's last message, summarize what was done, and state anything that remains unfinished.\n</system-reminder>",
            reason.directive()
        )));
        let request = ChatRequest {
            model: self.model.clone(),
            messages,
            tools: Vec::new(),
            temperature: None,
            max_tokens: self.output_token_limit(),
            effort: self.effort.clone(),
            prompt_cache: self.config.general.prompt_cache,
        };
        let (response, text_streamed) = self.stream_response(request, &mut *emit).await?;
        if let Some(usage) = response.usage {
            self.record_usage(usage);
            self.record_usage_event(usage, "final", 0, 0);
            dispatch(&self.bus, &mut *emit, AgentEvent::Usage(usage));
        }
        let mut content = response.content;
        if content.trim().is_empty() {
            content = self
                .last_assistant_text()
                .unwrap_or_else(|| self.fallback_answer());
        }
        if content.trim().is_empty() {
            content = self.fallback_answer();
        }
        if !text_streamed && !content.trim().is_empty() {
            dispatch(
                &self.bus,
                &mut *emit,
                AgentEvent::TextDelta(content.clone()),
            );
        }
        self.messages
            .push(Message::assistant(Some(content.clone()), Vec::new()));
        dispatch(&self.bus, &mut *emit, AgentEvent::AssistantMessage);
        result.text = content;
        result.stop_reason = reason;
        self.checkpoint("turn_end");
        self.bus.publish(Event::Status("idle".to_string()));
        dispatch(&self.bus, &mut *emit, AgentEvent::TurnStopped { reason });
        Ok(())
    }

    fn output_token_limit(&self) -> Option<u32> {
        if self.max_output_tokens > 0 {
            return Some(self.max_output_tokens);
        }
        let cap = crate::model_catalog::max_output_for(Some(self.provider.name()), &self.model)
            .unwrap_or(16_384)
            .clamp(256, 16_384);
        Some(cap as u32)
    }

    fn drop_empty_assistant_tail(&mut self) {
        let empty = self.messages.last().is_some_and(|message| {
            message.role == Role::Assistant
                && message.tool_calls.is_empty()
                && message.content.as_deref().unwrap_or("").trim().is_empty()
        });
        if empty {
            self.messages.pop();
        }
    }

    fn last_assistant_text(&self) -> Option<String> {
        self.messages.iter().rev().find_map(|message| {
            if message.role != Role::Assistant {
                return None;
            }
            message
                .content
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
    }

    fn fallback_answer(&self) -> String {
        let mut actions: Vec<String> = self
            .tool_results
            .iter()
            .rev()
            .take(5)
            .map(|result| result.name.clone())
            .collect();
        actions.reverse();
        if actions.is_empty() {
            "I stopped before producing a final answer. Please retry or rephrase the request."
                .to_string()
        } else {
            format!(
                "I stopped before producing a final answer. Recent actions: {}. Please retry or continue.",
                actions.join(", ")
            )
        }
    }

    /// Drain completion notifications from finished background subagents,
    /// if any. `None` means there is nothing to surface.
    fn take_subagent_notifications(&mut self) -> Option<Vec<String>> {
        let notifications = self.ctx.subagent.as_ref()?.take_notifications();
        (!notifications.is_empty()).then_some(notifications)
    }

    /// Append pending system reminders to the next user turn. Reminders never
    /// rewrite earlier messages, keeping provider cache prefixes stable.
    fn inject_reminders(&mut self) {
        self.check_file_changes();
        for completion in self.ctx.processes.take_completions() {
            self.pending_reminders.push(format!(
                "{completion}. Use process_output to read the result."
            ));
        }
        if let Some(runner) = &self.ctx.subagent {
            for notification in runner.take_notifications() {
                self.pending_reminders.push(notification);
            }
        }
        if self.pending_reminders.is_empty() {
            return;
        }
        let text = format!(
            "<system-reminder>\n{}\n</system-reminder>",
            self.pending_reminders.join("\n")
        );
        self.pending_reminders.clear();
        if let Some(last) = self.messages.last_mut()
            && last.role == Role::User
            && last.tool_calls.is_empty()
        {
            let content = last.content.get_or_insert_default();
            if !content.is_empty() {
                content.push_str("\n\n");
            }
            content.push_str(&text);
            return;
        }
        self.messages.push(Message::user(text));
    }

    fn check_file_changes(&mut self) {
        let mut changed = Vec::new();
        for (path, stamp) in &self.file_state {
            let Some(current) = FileStamp::capture(path) else {
                continue;
            };
            if current != *stamp {
                changed.push(path.clone());
            }
        }
        for path in changed {
            if let Some(stamp) = FileStamp::capture(&path) {
                self.file_state.insert(path.clone(), stamp);
            }
            self.pending_reminders.push(format!(
                "{} changed on disk since it was read. Re-read it before editing.",
                self.ctx.display(&path)
            ));
        }
    }

    fn observe_tool(&mut self, name: &str, args: &Value) {
        let paths = memory::paths_for_tool(name, args, &self.ctx.cwd);
        if paths.is_empty() {
            return;
        }

        // Lazily inject path-scoped rules the first time a matching file is
        // touched.
        let matching = self.memory.matching_rules(&paths);
        let mut newly_loaded = Vec::new();
        for index in matching {
            let rule = &self.memory.rules[index];
            if self.loaded_rules.insert(rule.id.clone()) {
                newly_loaded.push(rule.body.trim().to_string());
            }
        }
        if !newly_loaded.is_empty() {
            self.pending_reminders.push(format!(
                "Path-scoped project rule(s) loaded for the files just touched:\n{}",
                newly_loaded.join("\n\n")
            ));
        }

        match name {
            "read_file" => {
                for path in paths {
                    if let Some(stamp) = FileStamp::capture(&path) {
                        self.file_state.insert(path, stamp);
                    }
                }
            }
            "write_file" | "edit_file" | "apply_patch" => {
                for path in paths {
                    match FileStamp::capture(&path) {
                        Some(stamp) => {
                            self.file_state.insert(path, stamp);
                        }
                        None => {
                            self.file_state.remove(&path);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    async fn stream_response(
        &self,
        request: ChatRequest,
        emit: EventSink<'_>,
    ) -> Result<(ChatResponse, bool)> {
        let started = Instant::now();
        let _timing = crate::trace::provider();
        let mut stream = self
            .provider
            .chat_stream(request)
            .await
            .with_context(|| format!("provider '{}' request failed", self.provider.name()))?;

        let mut response: Option<ChatResponse> = None;
        let mut text_streamed = false;
        let mut first_token = false;
        loop {
            let event = tokio::select! {
                event = stream.next() => event,
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    if self.interrupt.load(Ordering::SeqCst) {
                        bail!("interrupted by user");
                    }
                    continue;
                }
            };
            let Some(event) = event else {
                break;
            };
            match event? {
                crate::provider::StreamEvent::TextDelta(delta) => {
                    if !first_token {
                        first_token = true;
                        crate::trace::record_first_token_us(
                            started.elapsed().as_micros().min(u64::MAX as u128) as u64,
                        );
                    }
                    text_streamed = true;
                    dispatch(&self.bus, &mut *emit, AgentEvent::TextDelta(delta));
                }
                crate::provider::StreamEvent::ReasoningDelta(delta) => {
                    if !first_token {
                        first_token = true;
                        crate::trace::record_first_token_us(
                            started.elapsed().as_micros().min(u64::MAX as u128) as u64,
                        );
                    }
                    dispatch(&self.bus, &mut *emit, AgentEvent::ReasoningDelta(delta));
                }
                crate::provider::StreamEvent::Finished(finished) => {
                    response = Some(finished);
                }
            }
        }
        let response = response.context("provider stream ended without a completion")?;
        Ok((response, text_streamed))
    }

    /// Check permissions and ask the approver when required.
    async fn authorize(
        &mut self,
        name: &str,
        args: &Value,
        read_only: bool,
        plan_step: Option<usize>,
        allowed_tools: &[String],
        emit: EventSink<'_>,
    ) -> std::result::Result<(), String> {
        // Spawning a subagent that can mutate the workspace is itself a
        // mutating action, even though the `task` tool only launches work.
        // Without this gate, Suggest mode would auto-approve delegation of
        // editing agents because `task` is marked read-only.
        let read_only = read_only && !((name == "task") && self.delegation_is_mutating(name, args));
        if self.write_allowed(name, args) {
            return Ok(());
        }
        if self.deny_edits && (is_mutation_tool(name) || name == "lsp_rename") {
            return Err(
                "the plan agent cannot edit project files; save plan documents to \
                 .palicode/PLAN.md, or switch to the build agent to implement"
                    .to_string(),
            );
        }
        let decision = self
            .permissions
            .check(name, args, read_only, plan_step.is_some());
        self.record_permission_event(name, args, &decision);
        if matches!(&decision, Decision::Ask(_))
            && allowed_tools
                .iter()
                .chain(
                    self.active_skill
                        .as_ref()
                        .map(|skill| skill.allowed_tools.iter())
                        .into_iter()
                        .flatten(),
                )
                .any(|allowed| tool_name_matches(allowed, name))
        {
            return Ok(());
        }
        match decision {
            Decision::Allow => Ok(()),
            Decision::Deny(reason) => {
                let _ = self
                    .run_hook(
                        HookEvent::PermissionDenied,
                        Some(name),
                        serde_json::json!({"message": reason, "tool": name}),
                    )
                    .await;
                let _ = self
                    .run_hook(
                        HookEvent::Notification,
                        Some(name),
                        serde_json::json!({"message": reason, "kind": "permission_denied"}),
                    )
                    .await;
                dispatch(
                    &self.bus,
                    &mut *emit,
                    AgentEvent::PermissionDenied {
                        tool: name.to_string(),
                        reason: reason.clone(),
                    },
                );
                Err(format!("permission denied: {reason}"))
            }
            Decision::Ask(reason) => {
                let request = ApprovalRequest {
                    tool: name.to_string(),
                    subject: subjects_for(name, args).join(", "),
                    arguments: args.clone(),
                    reason,
                    plan_step,
                };
                match self.approver.approve(&request).await {
                    Ok(ApprovalResponse::Allow) => Ok(()),
                    Ok(ApprovalResponse::AllowAlways) => {
                        if self.config.managed.disable_always_approve {
                            self.pending_reminders.push(
                                "Persistent approvals are disabled by enterprise managed policy; this approval is one-time."
                                    .to_string(),
                            );
                        } else {
                            self.permissions.allow_tool_for_session(name);
                        }
                        Ok(())
                    }
                    Ok(ApprovalResponse::AllowProject) => {
                        if self.config.managed.disable_always_approve {
                            self.pending_reminders.push(
                                "Project rules are disabled by enterprise managed policy; this approval is one-time."
                                    .to_string(),
                            );
                            return Ok(());
                        }
                        let rules = crate::approval::suggested_rules(name, args);
                        let mut saved = None;
                        for rule in rules {
                            match Config::add_project_rule(&self.ctx.cwd, &rule) {
                                Ok(path) => {
                                    self.permissions.add_rule(rule);
                                    saved = Some(path);
                                }
                                Err(err) => {
                                    return Err(format!("cannot save project rule: {err:#}"));
                                }
                            }
                        }
                        if let Some(path) = saved {
                            let trust_note = if self.config.project_trusted {
                                ""
                            } else {
                                " The workspace is not trusted yet; run `palicode trust` so project rules load."
                            };
                            self.pending_reminders.push(format!(
                                "A project allow rule was saved to {}.{trust_note}",
                                path.display()
                            ));
                        }
                        Ok(())
                    }
                    Ok(ApprovalResponse::AllowSaved) => {
                        if self.config.managed.disable_always_approve {
                            self.pending_reminders.push(
                                "Saved grants are disabled by enterprise managed policy; this approval is one-time."
                                    .to_string(),
                            );
                            return Ok(());
                        }
                        let policy = crate::approval::suggested_policy(name, args);
                        if policy.is_empty() {
                            self.permissions.allow_tool_for_session(name);
                            return Ok(());
                        }
                        let project = self
                            .ctx
                            .cwd
                            .canonicalize()
                            .unwrap_or_else(|_| self.ctx.cwd.clone())
                            .display()
                            .to_string();
                        for rule in policy {
                            if let Some(store) = &self.telemetry_store {
                                let effect = match rule.effect {
                                    crate::config::PermissionAction::Allow => "allow",
                                    crate::config::PermissionAction::Ask => "ask",
                                    crate::config::PermissionAction::Deny => "deny",
                                };
                                if let Err(err) = store.add_permission_grant(
                                    &project,
                                    &rule.action,
                                    &rule.resource,
                                    effect,
                                ) {
                                    return Err(format!("cannot save permission grant: {err:#}"));
                                }
                            }
                            self.permissions.add_grant(rule);
                        }
                        self.pending_reminders
                            .push("Saved a project-scoped permission grant.".to_string());
                        Ok(())
                    }
                    Ok(ApprovalResponse::Deny { reason }) => {
                        let _ = self
                            .run_hook(
                                HookEvent::Notification,
                                Some(name),
                                serde_json::json!({"message": reason, "kind": "permission_denied"}),
                            )
                            .await;
                        dispatch(
                            &self.bus,
                            &mut *emit,
                            AgentEvent::PermissionDenied {
                                tool: name.to_string(),
                                reason: reason.clone(),
                            },
                        );
                        Err(format!("permission denied: {reason}"))
                    }
                    Err(err) => Err(format!("approval failed: {err:#}")),
                }
            }
        }
    }

    /// Whether a `task` delegation would run a subagent whose resolved
    /// toolset can mutate the workspace. Mirrors the resolution in
    /// `SessionSubagentRunner` via `ToolRegistry::resolve_subagent_tools`.
    fn delegation_is_mutating(&self, name: &str, args: &Value) -> bool {
        if name != "task" {
            // task_dag only spawns anonymous read-only researchers.
            return false;
        }
        let definition = args
            .get("agent")
            .and_then(Value::as_str)
            .and_then(|agent| self.agent_definition(agent));
        let allowed: Vec<String> = args
            .get("allowed_tools")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        self.registry
            .resolve_subagent_tools(&allowed, definition.as_ref())
            .names()
            .iter()
            .any(|tool| crate::tools::is_subagent_mutation_tool(tool))
    }

    /// Clone the context for one tool call and attach a progress reporter.
    fn context_for_call(&self, id: &str) -> crate::tools::ToolContext {
        let mut ctx = self.ctx.clone();
        if let Some(tx) = &self.ctx.progress_tx {
            ctx.progress = Some(std::sync::Arc::new(crate::tools::ProgressReporter::new(
                tx.clone(),
                id,
            )));
        }
        ctx
    }

    /// Run pre-checks (parse, PreToolUse hook, authorization) for one call.
    async fn prepare_tool_call(
        &mut self,
        call: ToolCall,
        plan_step: Option<usize>,
        allowed_tools: &[String],
        emit: EventSink<'_>,
    ) -> Prepared {
        let mut call = call;
        let started = Instant::now();
        let finished = |call: ToolCall, error: String, started: Instant| Prepared::Finished {
            call,
            output: Err(error),
            duration_ms: started.elapsed().as_millis(),
            repeated: false,
        };

        // Repair the name and arguments before anything observes the call.
        let (mut args, repair_note) = {
            let names = self.registry.names();
            match crate::agent::tool_args::repair_tool_call(
                &call.name,
                &call.arguments,
                &names,
                |name| self.registry.get(name).map(|tool| tool.schema()),
            ) {
                Ok(repaired) => {
                    let note = repaired.note();
                    call.name = repaired.name;
                    call.arguments = repaired.arguments.to_string();
                    (repaired.arguments, note)
                }
                Err(failure) => {
                    dispatch(
                        &self.bus,
                        &mut *emit,
                        AgentEvent::ToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                        },
                    );
                    return finished(call, failure.message, started);
                }
            }
        };

        dispatch(
            &self.bus,
            &mut *emit,
            AgentEvent::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            },
        );
        if let Some(note) = &repair_note {
            debug!(tool = %call.name, note = %note, "repaired tool call");
        }

        let read_only = self
            .registry
            .get(&call.name)
            .map(|tool| tool.read_only())
            .unwrap_or(false);
        let signature = canonical_tool_signature(&call);
        let epoch = self.progress.mutations;
        let (seen, seen_epoch) = self
            .progress
            .signatures
            .get(&signature)
            .copied()
            .unwrap_or((0, epoch));
        self.progress
            .signatures
            .insert(signature, (seen.saturating_add(1), epoch));
        self.progress.tool_calls = self.progress.tool_calls.saturating_add(1);
        if read_only && seen > 0 && seen_epoch == epoch {
            let note = format!(
                "This exact `{}` call was already executed in this turn. \
                 Reuse the previous result instead of repeating it.",
                call.name
            );
            return Prepared::Finished {
                call,
                output: Ok(crate::tools::ToolOutput::text(note)),
                duration_ms: started.elapsed().as_millis(),
                repeated: true,
            };
        }

        let pre = self
            .run_hook(
                HookEvent::PreToolUse,
                Some(&call.name),
                serde_json::json!({
                    "tool_name": call.name.clone(),
                    "tool_input": args.clone(),
                    "plan_step": plan_step,
                }),
            )
            .await;
        if pre.blocked {
            let reason = pre
                .reason
                .unwrap_or_else(|| "blocked by PreToolUse hook".to_string());
            let error = format!("blocked by PreToolUse hook: {reason}");
            return finished(call, error, started);
        }
        if let Some(updated) = pre.updated_input {
            call.arguments = updated.to_string();
            args = updated;
        }

        let Some(tool) = self.registry.get(&call.name) else {
            let error = format!("unknown tool '{}'", call.name);
            return finished(call, error, started);
        };

        let pre_error = self
            .authorize(
                &call.name,
                &args,
                tool.read_only(),
                plan_step,
                allowed_tools,
                &mut *emit,
            )
            .await
            .err();
        Prepared::Ready(PreparedToolCall {
            call,
            args,
            started,
            pre_error,
            repair_note,
            repeated: false,
        })
    }

    fn tool_is_concurrency_safe(&self, name: &str) -> bool {
        self.registry
            .get(name)
            .map(|tool| tool.concurrency_safe())
            .unwrap_or(false)
    }

    /// Post-execution phase: PostToolUse hook, diffs, skill activation, result
    /// event, and message bookkeeping all happen in call order.
    async fn finish_ready(
        &mut self,
        ready: PreparedToolCall,
        output: std::result::Result<ToolOutput, String>,
        emit: EventSink<'_>,
    ) -> Observation {
        let duration_ms = ready.started.elapsed().as_millis();
        let PreparedToolCall {
            call,
            args,
            pre_error,
            repair_note,
            repeated,
            ..
        } = ready;
        for path in mutation_paths(&call.name, &args) {
            self.turn_files.insert(path.clone());
            self.changed_files.insert(path);
        }
        self.check_scope(&call.name, &args);
        let output = match pre_error {
            Some(error) => Err(error),
            None => match output {
                Ok(tool_output) => {
                    self.observe_tool(&call.name, &args);
                    if let Some(diff) = &tool_output.diff {
                        dispatch(
                            &self.bus,
                            &mut *emit,
                            AgentEvent::Diff {
                                tool: call.name.clone(),
                                diff: truncate_middle(diff, 200_000),
                            },
                        );
                    }
                    let response = tool_output.content.clone();
                    let post = self
                        .run_hook(
                            HookEvent::PostToolUse,
                            Some(&call.name),
                            serde_json::json!({
                                "tool_name": call.name.clone(),
                                "tool_response": response,
                                "is_error": false,
                            }),
                        )
                        .await;
                    if post.blocked {
                        Err(format!(
                            "blocked by PostToolUse hook: {}",
                            post.reason.unwrap_or_else(|| "no reason given".to_string())
                        ))
                    } else {
                        let mut tool_output = tool_output;
                        if let Some(replacement) = post.replace_output {
                            tool_output.content = replacement;
                        }
                        Ok(tool_output)
                    }
                }
                Err(error) => {
                    let post = self
                        .run_hook(
                            HookEvent::PostToolUseFailure,
                            Some(&call.name),
                            serde_json::json!({
                                "tool_name": call.name.clone(),
                                "tool_response": error,
                                "is_error": true,
                            }),
                        )
                        .await;
                    if post.blocked {
                        Err(format!(
                            "blocked by PostToolUse hook: {}",
                            post.reason.unwrap_or_else(|| "no reason given".to_string())
                        ))
                    } else {
                        Err(error)
                    }
                }
            },
        };

        let output = match repair_note {
            Some(note) => match output {
                Ok(mut tool_output) => {
                    tool_output.content =
                        format!("[args repaired] {note}\n{}", tool_output.content);
                    Ok(tool_output)
                }
                Err(error) => Err(format!("[args repaired] {note}\n{error}")),
            },
            None => output,
        };

        if let Ok(tool_output) = &output {
            if let Some(diff) = &tool_output.diff {
                if self.turn_diffs.len() >= 8 {
                    self.turn_diffs.remove(0);
                }
                self.turn_diffs.push(truncate_middle(diff, 8_000));
            }
            if let Some(activation) = &tool_output.activation {
                self.active_skill = Some(activation.clone());
            }
        }
        self.finish_observation(call, output, duration_ms, repeated, &mut *emit)
    }

    fn record_observation(&mut self, observation: Observation) {
        self.track_progress(&observation);
        self.messages
            .push(Message::tool_result(&observation.id, observation.output));
        if !observation.images.is_empty() {
            self.messages.push(Message::user_with_images(
                "The tool returned the following image attachment(s).",
                observation.images,
            ));
        }
        self.checkpoint("tool_result");
    }

    /// Update the per-turn anti-loop counters after one tool result.
    fn track_progress(&mut self, observation: &Observation) {
        let read_only = self
            .registry
            .get(&observation.name)
            .map(|tool| tool.read_only())
            .unwrap_or(false);
        if is_mutation_tool(&observation.name) && !observation.is_error {
            self.progress.mutations = self.progress.mutations.saturating_add(1);
            self.progress.consecutive_unproductive = 0;
            self.progress.warned = false;
            return;
        }
        if observation.is_error || observation.repeated {
            self.progress.consecutive_unproductive =
                self.progress.consecutive_unproductive.saturating_add(1);
        } else if read_only {
            self.progress.read_only_calls = self.progress.read_only_calls.saturating_add(1);
            let hash = hash_text(&observation.output);
            match self.progress.result_hashes.entry(hash) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(1);
                    self.progress.consecutive_unproductive = 0;
                    self.progress.warned = false;
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    self.progress.consecutive_unproductive =
                        self.progress.consecutive_unproductive.saturating_add(1);
                }
            }
            if self.research_reminder_calls > 0
                && self.progress.read_only_calls == self.research_reminder_calls
                && !self.progress.research_nudged
            {
                self.progress.research_nudged = true;
                self.pending_reminders.push(
                    "You have made many read-only calls without changing anything. Stop exploring and answer, or make the change now."
                        .to_string(),
                );
            }
        } else {
            self.progress.consecutive_unproductive = 0;
            self.progress.warned = false;
        }
        if self.no_progress_warn > 0
            && self.progress.consecutive_unproductive >= self.no_progress_warn
            && !self.progress.warned
        {
            self.progress.warned = true;
            self.pending_reminders.push(
                "You are repeating work or getting no new information. Change approach or answer now."
                    .to_string(),
            );
        }
    }

    fn finish_observation(
        &mut self,
        call: ToolCall,
        output: std::result::Result<ToolOutput, String>,
        duration_ms: u128,
        repeated: bool,
        emit: EventSink<'_>,
    ) -> Observation {
        let error_text = output.as_ref().err().cloned();
        let (content, images, is_error, metadata) = match output {
            Ok(ToolOutput {
                content,
                attachments,
                metadata,
                ..
            }) => (
                content,
                attachments
                    .into_iter()
                    .map(|image| ImageContent {
                        mime: image.mime,
                        data_base64: image.data_base64,
                    })
                    .collect(),
                false,
                metadata,
            ),
            Err(error) => (
                format!(
                    "ERROR: {error}\n\
                     [reflection] {playbook}",
                    playbook = error_playbook(&call.name)
                ),
                Vec::new(),
                true,
                crate::tools::OutputMetadata::default(),
            ),
        };
        let signature = canonical_tool_signature(&call);
        if is_error {
            *self.failure_counts.entry(signature).or_insert(0) += 1;
        } else {
            self.failure_counts.remove(&signature);
        }
        let limit = self.max_tool_result_chars.min(self.ctx.max_output_bytes);
        let content = truncate_middle(&content, limit);
        if let Some(path) = metadata.plan_path.clone() {
            let plan_content = self
                .ctx
                .resolve(&path)
                .ok()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .unwrap_or_default();
            self.plan_state = PlanState::Review;
            self.plan_path = Some(path.clone());
            self.plan_revision = self.plan_revision.saturating_add(1);
            self.plan_submitted_turn = true;
            self.persist_plan_state();
            if let Some(store) = &self.telemetry_store {
                let _ =
                    store.record_plan_event(&self.ctx.session_id, "submitted", self.plan_revision);
            }
            dispatch(
                &self.bus,
                &mut *emit,
                AgentEvent::PlanSubmitted {
                    path,
                    content: plan_content,
                },
            );
        }
        self.record_tool_event(
            &call,
            !is_error,
            metadata.bytes.unwrap_or(content.len()),
            duration_ms,
            error_text.as_deref(),
        );
        if let Some(otel) = &self.otel
            && let Some(detail) = otel.tool_content(&content)
        {
            otel.record_log(
                9,
                "tool.result",
                self.otel_attributes(vec![("tool", call.name.clone()), ("content", detail)]),
            );
        }
        debug!(
            tool = %call.name,
            ms = duration_ms,
            is_error,
            repeated,
            "tool observation"
        );
        dispatch(
            &self.bus,
            &mut *emit,
            AgentEvent::ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                output: content.clone(),
                is_error,
                duration_ms,
                metadata: metadata.clone(),
            },
        );
        self.tool_results.push(ToolRunRecord {
            id: call.id.clone(),
            name: call.name.clone(),
            output: content.clone(),
            is_error,
            duration_ms: u64::try_from(duration_ms).unwrap_or(u64::MAX),
            metadata,
        });
        self.bus.publish(Event::Status("thinking".to_string()));

        Observation {
            id: call.id,
            name: call.name,
            output: content,
            images,
            is_error,
            repeated,
        }
    }
}

fn dispatch(bus: &EventBus, emit: &mut (dyn FnMut(AgentEvent) + Send), event: AgentEvent) {
    bus.publish(Event::Agent(event.clone()));
    emit(event);
}

fn tool_signature(call: &ToolCall) -> String {
    canonical_tool_signature(call)
}

/// Canonical tool+args signature so JSON key order does not create false
/// "new" calls.
fn canonical_tool_signature(call: &ToolCall) -> String {
    let args = serde_json::from_str::<Value>(&call.arguments)
        .map(|value| value.to_string())
        .unwrap_or_else(|_| call.arguments.trim().to_string());
    format!("{}:{}", call.name, args)
}

pub(crate) fn capability_tools(
    capability: crate::agents::AgentCapability,
) -> &'static [&'static str] {
    const READ: &[&str] = &[
        "read_file",
        "read_media",
        "list_dir",
        "glob",
        "grep",
        "repo_map",
        "retrieve",
        "git_status",
        "git_diff",
        "git_log",
        "git_show",
        "git_blame",
        "lsp_diagnostics",
        "lsp_definition",
        "lsp_references",
        "lsp_symbols",
        "web_fetch",
        "web_search",
        "ask_user",
        "todo_read",
    ];
    const EXECUTE: &[&str] = &[
        "read_file",
        "read_media",
        "list_dir",
        "glob",
        "grep",
        "repo_map",
        "retrieve",
        "git_status",
        "git_diff",
        "git_log",
        "git_show",
        "git_blame",
        "lsp_diagnostics",
        "lsp_definition",
        "lsp_references",
        "lsp_symbols",
        "web_fetch",
        "web_search",
        "ask_user",
        "todo_read",
        "run_shell",
        "start_process",
        "process_output",
        "process_stop",
        "test_runner",
    ];
    match capability {
        crate::agents::AgentCapability::ReadOnly => READ,
        crate::agents::AgentCapability::ReadWrite => {
            // A read-write agent keeps the read surface plus edits.
            &[
                "read_file",
                "read_media",
                "list_dir",
                "glob",
                "grep",
                "repo_map",
                "retrieve",
                "git_status",
                "git_diff",
                "git_log",
                "git_show",
                "git_blame",
                "lsp_diagnostics",
                "lsp_definition",
                "lsp_references",
                "lsp_symbols",
                "web_fetch",
                "web_search",
                "ask_user",
                "todo_read",
                "write_file",
                "edit_file",
                "multi_edit",
                "apply_patch",
                "replace_symbol",
                "insert_after_symbol",
                "lsp_rename",
                "todo_write",
            ]
        }
        crate::agents::AgentCapability::Execute => EXECUTE,
        crate::agents::AgentCapability::All => {
            // Empty allowlist means "no capability restriction".
            &[]
        }
    }
}

fn classify_tool_error(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        "timeout".to_string()
    } else if lower.contains("permission")
        || lower.contains("denied")
        || lower.contains("approval")
        || lower.contains("plan mode")
    {
        "permission".to_string()
    } else if lower.contains("schema")
        || lower.contains("invalid argument")
        || lower.contains("missing field")
        || lower.contains("unknown tool")
    {
        "schema".to_string()
    } else if lower.contains("provider") || lower.contains("http") || lower.contains("status") {
        "provider".to_string()
    } else {
        "other".to_string()
    }
}

fn hash_text(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Cheap intent heuristic used to add an answer-first reminder. It never
/// disables tools; it only nudges the model to answer questions directly.
fn looks_like_question(input: &str) -> bool {
    let text = input.trim().to_ascii_lowercase();
    if text.is_empty() || text.starts_with('/') || text.starts_with('!') {
        return false;
    }
    const STARTS: &[&str] = &[
        "what",
        "why",
        "how",
        "when",
        "where",
        "who",
        "which",
        "explain",
        "compare",
        "describe",
        "tell me",
        "is ",
        "are ",
        "can ",
        "could ",
        "should ",
        "would ",
        "do ",
        "does ",
        "did ",
        "recommend",
        "suggest",
        "summarize",
        "summarise",
        "thoughts on",
    ];
    STARTS.iter().any(|start| text.starts_with(start))
}

fn mutation_paths(name: &str, args: &Value) -> Vec<String> {
    match name {
        "write_file" | "edit_file" | "multi_edit" | "replace_symbol" | "insert_after_symbol" => {
            args.get("path")
                .and_then(Value::as_str)
                .map(|path| vec![path.to_string()])
                .unwrap_or_default()
        }
        "apply_patch" => args
            .get("patch")
            .and_then(Value::as_str)
            .and_then(|patch| crate::tools::patch::parse_unified_patch(patch).ok())
            .map(|files| {
                files
                    .into_iter()
                    .filter_map(|file| file.new_path.or(file.old_path))
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn scope_allows(path: &str, scope: &[String]) -> bool {
    let path = path.trim_start_matches("./");
    for entry in scope {
        let entry = entry.trim_start_matches("./");
        if entry == path {
            return true;
        }
        if entry.ends_with('/') && path.starts_with(entry) {
            return true;
        }
        if entry.contains('*')
            && globset::Glob::new(entry)
                .map(|glob| glob.compile_matcher().is_match(path))
                .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

fn is_mutation_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file"
            | "edit_file"
            | "multi_edit"
            | "apply_patch"
            | "replace_symbol"
            | "insert_after_symbol"
    )
}

/// Per-tool recovery hints appended to a failed observation.
fn error_playbook(name: &str) -> &'static str {
    match name {
        "read_file" => {
            "Check the path (glob/list_dir) and read a smaller range with offset/limit if the file is large."
        }
        "edit_file" => {
            "Re-read the file first. old_string must match exactly and be unique; include more surrounding context or set replace_all."
        }
        "multi_edit" => {
            "Re-read the file and apply edits in order; every old_string must exist and be unique unless replace_all is set."
        }
        "write_file" => {
            "Check the path, parent directory permissions, and that the content is a complete file."
        }
        "apply_patch" => {
            "Use a unified diff with ---/+++ headers and valid @@ hunk ranges; re-read the file before retrying."
        }
        "run_shell" => {
            "Check the command, working directory, and exit code. Do not run interactive commands; use a non-interactive flag."
        }
        "test_runner" => {
            "Read the first failing test and its output. Fix the cause, then run the narrowest test again."
        }
        "grep" | "glob" => {
            "Simplify the pattern, check the path filter, and try a broader search before concluding the code is absent."
        }
        "git_status" | "git_diff" | "git_log" | "git_show" => {
            "Check that the workspace is a git repository and that the ref/path exists."
        }
        _ => "Diagnose the cause before proceeding; do not repeat the same call unchanged.",
    }
}

struct Observation {
    id: String,
    output: String,
    images: Vec<ImageContent>,
    name: String,
    is_error: bool,
    repeated: bool,
}

const COMPACTOR_PROMPT: &str = "You are compacting a coding-agent conversation for long-horizon continuation. \n\
     Preserve: the user's goals, decisions, files changed, commands/tests run and their outcomes, \n\
     unresolved failures, plan status, and concrete next steps. Drop chit-chat and redundant tool output. \n\
     Return a concise but complete summary as plain text.";

fn render_transcript(messages: &[Message]) -> String {
    let mut output = String::new();
    for message in messages {
        let label = match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        output.push_str(label);
        if let Some(id) = &message.tool_call_id {
            output.push_str(&format!(" ({id})"));
        }
        output.push_str(": ");
        if let Some(content) = &message.content {
            output.push_str(&truncate_middle(content, 4_000));
        }
        for call in &message.tool_calls {
            output.push_str(&format!(
                "\n  tool_call {} {}",
                call.name,
                truncate_middle(&call.arguments, 500)
            ));
        }
        output.push_str("\n\n");
    }
    truncate_middle(&output, 120_000)
}

pub(crate) fn build_hook_engine(config: &Config, cwd: &Path, shell: &str) -> HookEngine {
    let mut hooks = config.hooks.clone();
    if config.project_trusted {
        hooks.rules.extend(crate::plugins::hook_rules(cwd, true));
    }
    HookEngine::new(&hooks, cwd, shell)
}

fn compose_system_prompt(base: &str, memory: &ProjectMemory, ctx: &ToolContext) -> String {
    compose_system_prompt_with(base, memory, ctx, true)
}

fn compose_system_prompt_with(
    base: &str,
    memory: &ProjectMemory,
    ctx: &ToolContext,
    include_agents: bool,
) -> String {
    let mut prompt = base.to_string();
    let memory = memory.render_prompt();
    if !memory.trim().is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&memory);
    }
    let skills = ctx
        .skills
        .lock()
        .map(|skills| skills.prompt_index())
        .unwrap_or_default();
    if !skills.trim().is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&skills);
    }
    if include_agents {
        let agents = ctx
            .agents
            .lock()
            .map(|agents| agents.prompt_index())
            .unwrap_or_default();
        if !agents.trim().is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&agents);
        }
    }
    prompt
}

/// Append the project context sections shared by primary and subagent
/// prompts: repo map (budgeted for non-Full profiles), conventions and ADRs.
fn append_context_sections(prompt: &mut String, cwd: &Path, profile: ModelProfile) {
    if profile != ModelProfile::Full {
        prompt.push_str("\n\n");
        prompt.push_str(
            &crate::context::repo_map::prompt_section(
                cwd,
                crate::context::repo_map::default_budget(),
            )
            .unwrap_or_else(|| crate::context::repo_map::hint().to_string()),
        );
    }
    if let Some(conventions) = crate::context::conventions::prompt_section(cwd) {
        prompt.push_str("\n\n");
        prompt.push_str(&conventions);
    }
    let decisions = crate::context::adr::prompt_index(cwd);
    if !decisions.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&decisions);
    }
}

fn tool_conditional_rules(has_task: bool, has_ask_user: bool) -> Vec<&'static str> {
    let mut rules = Vec::new();
    if has_task {
        rules.push(
            "- Use the task tool for a single read-only research subtask that would otherwise \
             flood the conversation.",
        );
        rules.push(
            "- Use task_dag for several independent read-only research steps that can run in \
             parallel.",
        );
    }
    if has_ask_user {
        rules.push(
            "- Use ask_user when the request is ambiguous, needs a decision, or requires choosing \
             between approaches.",
        );
    }
    rules
}

fn is_tool_conditional_rule(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("- Use the task tool for")
        || line.starts_with("- Use task_dag for")
        || line.starts_with("- Use ask_user when")
}

/// Insert rules for tools that are actually registered. The helper removes any
/// previously injected rules first, so it is safe to call on every recompose.
fn apply_tool_conditional_rules(base: &str, has_task: bool, has_ask_user: bool) -> String {
    let rules = tool_conditional_rules(has_task, has_ask_user);
    let mut lines: Vec<&str> = base
        .lines()
        .filter(|line| !is_tool_conditional_rule(line))
        .collect();
    let Some(rules_at) = lines.iter().position(|line| line.trim_end() == "Rules:") else {
        // Custom prompts without a Rules block are left untouched.
        return base.to_string();
    };
    for (offset, rule) in rules.iter().enumerate() {
        lines.insert(rules_at + 1 + offset, rule);
    }
    lines.join("\n")
}

fn tool_name_matches(allowed: &str, name: &str) -> bool {
    let allowed = allowed.trim();
    if allowed == "*" {
        return true;
    }
    let base = allowed.split('(').next().unwrap_or(allowed);
    let lower = base.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "bash" | "shell" => "run_shell",
        "read" => "read_file",
        "write" => "write_file",
        "edit" => "edit_file",
        "multiedit" => "multi_edit",
        "patch" => "apply_patch",
        other => other,
    };
    canonical == name
}

fn is_context_overflow(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    [
        "context length",
        "context window",
        "context too long",
        "too many tokens",
        "maximum context",
        "input is too long",
        "exceeds the context",
        "token limit",
        "prompt is too long",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Scale the default compaction thresholds down for small windows and local
/// models. Explicit user values are left alone.
fn calibrate_compaction(
    config: &Config,
    provider: &str,
    model: &str,
    profile: ModelProfile,
    after_chars: usize,
    keep_messages: usize,
) -> (usize, usize) {
    const DEFAULT_AFTER: usize = 120_000;
    const DEFAULT_KEEP: usize = 12;
    let window =
        crate::token::context_window_with_override(provider, model, config.general.context_window);
    let ratio = crate::token::chars_per_token(provider, model);
    let mut after = after_chars;
    let mut keep = keep_messages;
    if after == DEFAULT_AFTER && (profile == ModelProfile::Local || window <= 32_768) {
        let target_tokens = (window as f64 * 0.55).min(96_000.0);
        after = ((target_tokens * ratio) as usize).clamp(8_000, DEFAULT_AFTER);
    }
    if keep == DEFAULT_KEEP && (profile == ModelProfile::Local || window <= 16_384) {
        keep = 6;
    }
    (after, keep)
}

pub fn default_system_prompt(cwd: &Path) -> String {
    let date = crate::util::text::date_iso();
    let date = if date.is_empty() {
        String::new()
    } else {
        format!("Today is {date}. ")
    };
    format!(
        "You are palicode, a terminal coding agent working in {cwd}.\n\
         {date}You complete tasks by calling tools, observing results, and iterating.\n\n\
         Rules:\n\
         - If the user asks a question, requests an explanation, or asks for a recommendation, \
          answer directly and concisely. Call tools only when the answer depends on this \
          repository or on fresh external information.\n\
         - Before your first tool call, state in one line what you are looking for.\n\
         - Stop exploring once you can answer. Prefer a few focused calls over a survey.\n\
         - Never read whole large files: use grep/glob and small offset/limit ranges.\n\
         - Read a file before editing it. Use grep/glob to locate code instead of guessing paths.\n\
         - Use edit_file for one localized change; use apply_patch for multi-file or multi-hunk changes.\n\
         - For work with three or more steps, call todo_write and keep exactly one item in_progress.\n\
         - Issue independent read-only calls (grep, glob, read_file) together; the harness runs \
          them concurrently.\n\
         - All paths are relative to the working directory and confined to the sandbox.\n\
         - Verify your work with run_shell (tests, build, git diff) before claiming success.\n\
         - Never invent file contents or command output. If something fails, report it and fix it.\n\
         - Keep answers concise and lead with the outcome. If you are cut off or blocked, say \
          what remains instead of stopping silently.",
        cwd = cwd.display(),
        date = date
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ApprovalMode;
    use crate::provider::types::ProviderStream;
    use crate::provider::{ChatResponse, StreamEvent, ToolCall};
    use crate::tools::ToolRegistry;
    use crate::tools::task::SubagentRequest;
    use async_trait::async_trait;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tempfile::tempdir;

    struct ScriptedProvider {
        responses: Mutex<VecDeque<ChatResponse>>,
        name: &'static str,
    }

    impl ScriptedProvider {
        fn new(responses: Vec<ChatResponse>) -> Arc<Self> {
            Self::named("scripted", responses)
        }

        /// A scripted provider under a frontier name, so profile resolution
        /// keeps the full tool surface (task, subagents, MCP, ...).
        fn named(name: &'static str, responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses.into()),
                name,
            })
        }
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            self.name
        }

        fn base_url(&self) -> &str {
            "http://localhost"
        }

        async fn chat_stream(&self, _request: ChatRequest) -> Result<ProviderStream> {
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
            Ok(vec![self.name.to_string()])
        }
    }

    struct NamedProvider(&'static str);

    #[async_trait]
    impl Provider for NamedProvider {
        fn name(&self) -> &str {
            self.0
        }

        fn base_url(&self) -> &str {
            "http://localhost"
        }

        async fn chat_stream(&self, _request: ChatRequest) -> Result<ProviderStream> {
            let (tx, stream) = ProviderStream::channel(2);
            tx.send(Ok(StreamEvent::Finished(ChatResponse::default())))
                .await
                .unwrap();
            drop(tx);
            Ok(stream)
        }

        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    struct RecordingSink {
        snapshots: Mutex<Vec<(String, usize)>>,
    }

    impl RecordingSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                snapshots: Mutex::new(Vec::new()),
            })
        }
    }

    impl CheckpointSink for RecordingSink {
        fn checkpoint(&self, messages: &[Message], kind: &str) {
            self.snapshots
                .lock()
                .unwrap()
                .push((kind.to_string(), messages.len()));
        }
    }

    fn write_then_finish() -> Vec<ChatResponse> {
        vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "a.txt", "content": "x"}).to_string(),
                }],
                usage: None,
                finish_reason: Some("tool_calls".to_string()),
            },
            ChatResponse {
                content: "finished".to_string(),
                ..ChatResponse::default()
            },
        ]
    }

    fn test_config(mode: ApprovalMode) -> Config {
        let mut config = Config::default();
        config.general.approval_mode = mode;
        config
    }

    fn context(root: &Path) -> ToolContext {
        ToolContext::from_config(root, &Config::default().tools).unwrap()
    }

    #[tokio::test]
    async fn compaction_pins_todos_and_verification() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.compact_after_chars = 1;
        config.general.compact_keep_messages = 2;
        let provider = ScriptedProvider::new(vec![ChatResponse {
            content: "SUMMARY".to_string(),
            ..ChatResponse::default()
        }]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.import_messages(vec![
            Message::system("system"),
            Message::user("x".repeat(400)),
            Message::user("recent"),
        ]);
        session
            .ctx
            .todos
            .lock()
            .unwrap()
            .push(crate::tools::todo::TodoItem {
                content: "write the test".to_string(),
                status: "in_progress".to_string(),
                active_form: None,
            });
        session.changed_files.insert("src/lib.rs".to_string());
        session.last_verify = Some(VerifyOutcome {
            command: "cargo test".to_string(),
            success: false,
            detail: "1 failed".to_string(),
        });
        assert!(session.force_compact(None).await.unwrap());
        let text = transcript(&session);
        assert!(text.contains("[pinned context]"));
        assert!(text.contains("write the test"));
        assert!(text.contains("src/lib.rs"));
        assert!(text.contains("FAILED"));
    }

    #[tokio::test]
    async fn exports_and_imports_session_history() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = ScriptedProvider::new(vec![ChatResponse {
            content: "hello back".to_string(),
            ..ChatResponse::default()
        }]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.run_turn("hello", &mut |_| {}).await.unwrap();
        let messages = session.export_messages();
        assert!(
            messages
                .iter()
                .any(|message| message.content.as_deref() == Some("hello"))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.content.as_deref() == Some("hello back"))
        );

        session.reset();
        assert_eq!(session.messages().len(), 1);
        session.import_messages(messages);
        assert!(
            session
                .messages()
                .iter()
                .any(|message| message.content.as_deref() == Some("hello back"))
        );
    }

    #[tokio::test]
    async fn emits_response_timing_stats() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = ScriptedProvider::new(vec![ChatResponse {
            content: "hello there".to_string(),
            ..ChatResponse::default()
        }]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let mut events = Vec::new();
        session
            .run_turn("hi", &mut |event| events.push(event))
            .await
            .unwrap();
        let stats = events.iter().find_map(|event| match event {
            AgentEvent::ResponseStats {
                duration_ms,
                completion_tokens,
                estimated,
                model,
            } => Some((*duration_ms, *completion_tokens, *estimated, model.clone())),
            _ => None,
        });
        let (_, tokens, estimated, model) = stats.expect("missing response stats");
        assert!(tokens > 0);
        assert!(estimated);
        assert_eq!(model, "scripted/scripted");
    }

    #[tokio::test]
    async fn checkpoint_sink_receives_turn_snapshots() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = ScriptedProvider::new(vec![ChatResponse {
            content: "ok".to_string(),
            ..ChatResponse::default()
        }]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let sink = RecordingSink::new();
        session.set_checkpoint_sink(sink.clone());
        session.run_turn("hello", &mut |_| {}).await.unwrap();
        let snapshots = sink.snapshots.lock().unwrap();
        let kinds: Vec<&str> = snapshots.iter().map(|(kind, _)| kind.as_str()).collect();
        assert!(kinds.contains(&"turn_start"));
        assert!(kinds.contains(&"turn_end"));
        assert!(snapshots.iter().any(|(_, len)| *len >= 3));
    }

    #[tokio::test]
    async fn resumes_after_an_interrupted_tool_call() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = ScriptedProvider::new(vec![]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.import_messages(vec![
            Message::system("sys"),
            Message::assistant(
                Some(String::new()),
                vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "write_file".to_string(),
                    arguments: "{\"path\":\"a\",\"content\":\"x\"}".to_string(),
                }],
            ),
        ]);
        let messages = session.messages();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
        assert!(
            messages[2]
                .content
                .as_deref()
                .unwrap_or("")
                .starts_with("ERROR:")
        );
    }

    #[tokio::test]
    async fn compacts_old_history_into_a_summary() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.compact_after_chars = 1_000;
        config.general.compact_keep_messages = 2;
        let provider = ScriptedProvider::new(vec![ChatResponse {
            content: "SUMMARY".to_string(),
            ..ChatResponse::default()
        }]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.import_messages(vec![
            Message::system("system"),
            Message::user("x".repeat(2_000)),
            Message::assistant(Some("old answer".to_string()), Vec::new()),
            Message::assistant(Some("another old answer".to_string()), Vec::new()),
            Message::user("recent question"),
        ]);
        assert!(session.maybe_compact().await.unwrap());
        let messages = session.messages();
        assert!(messages.len() < 4);
        assert!(
            messages.iter().any(|message| message
                .content
                .as_deref()
                .unwrap_or("")
                .contains("SUMMARY"))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.content.as_deref() == Some("recent question"))
        );
    }

    #[tokio::test]
    async fn reports_context_categories() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("PALICODE.md"), "Use tabs.\n").unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = ScriptedProvider::new(vec![]);
        let session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let report = session.context_report();
        assert!(report.contains("project memory"));
        assert!(report.contains("tool schemas"));
        assert!(report.contains("conversation"));
        let usage = session.context_usage();
        assert!(usage.window >= 128_000);
        assert!(usage.memory > 0);
    }

    #[tokio::test]
    async fn loads_instructions_and_lazily_injects_path_scoped_rules() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("PALICODE.md"),
            "PROJECT-RULE-ALPHA: use tabs.\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/rules")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/rules/rust.md"),
            "---\ndescription: Rust only\npaths:\n  - src/**/*.rs\n---\nRUST-ONLY-RULE: prefer small functions.\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                tool_calls: vec![ToolCall {
                    id: "read_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: json!({"path": "src/main.rs"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        assert!(session.system_prompt().contains("PROJECT-RULE-ALPHA"));
        assert!(!session.system_prompt().contains("RUST-ONLY-RULE"));

        session.run_turn("inspect", &mut |_| {}).await.unwrap();
        let all = session
            .messages()
            .iter()
            .filter_map(|message| message.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("RUST-ONLY-RULE"));
        assert!(all.contains("Path-scoped project rule"));
    }

    #[tokio::test]
    async fn forced_compaction_keeps_the_current_task_alive() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = ScriptedProvider::new(vec![ChatResponse {
            content: "STRUCTURED SUMMARY".to_string(),
            ..ChatResponse::default()
        }]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.import_messages(vec![
            Message::system("system"),
            Message::user("old task ".repeat(500)),
            Message::assistant(Some("old answer".to_string()), Vec::new()),
            Message::user("CURRENT TASK keep me"),
        ]);

        assert!(
            session
                .force_compact(Some("focus on the API contract"))
                .await
                .unwrap()
        );
        let messages = session.messages();
        assert!(
            messages
                .iter()
                .any(|message| message.content.as_deref() == Some("CURRENT TASK keep me"))
        );
        assert!(messages.iter().any(|message| {
            message
                .content
                .as_deref()
                .unwrap_or("")
                .contains("STRUCTURED SUMMARY")
        }));
    }

    #[tokio::test]
    async fn reactive_compaction_retries_an_overflow_turn() {
        struct OverflowProvider {
            responses: Mutex<VecDeque<std::result::Result<ChatResponse, String>>>,
        }

        #[async_trait]
        impl Provider for OverflowProvider {
            fn name(&self) -> &str {
                "overflow"
            }

            fn base_url(&self) -> &str {
                "http://localhost"
            }

            async fn chat_stream(&self, _request: ChatRequest) -> Result<ProviderStream> {
                let result = self
                    .responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| {
                        Ok(ChatResponse {
                            content: "done".to_string(),
                            ..ChatResponse::default()
                        })
                    });
                match result {
                    Ok(response) => {
                        let (tx, stream) = ProviderStream::channel(4);
                        tx.send(Ok(StreamEvent::Finished(response))).await.unwrap();
                        drop(tx);
                        Ok(stream)
                    }
                    Err(error) => Err(anyhow::anyhow!(error)),
                }
            }

            async fn list_models(&self) -> Result<Vec<String>> {
                Ok(Vec::new())
            }
        }

        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = Arc::new(OverflowProvider {
            responses: Mutex::new(
                vec![
                    Err("400: context length exceeded the maximum context window".to_string()),
                    Ok(ChatResponse {
                        content: "SUMMARY AFTER OVERFLOW".to_string(),
                        ..ChatResponse::default()
                    }),
                    Ok(ChatResponse {
                        content: "recovered".to_string(),
                        ..ChatResponse::default()
                    }),
                ]
                .into(),
            ),
        });
        let mut session = AgentSession::new(
            provider,
            "overflow".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.import_messages(vec![
            Message::system("system"),
            Message::user("old ".repeat(2_000)),
            Message::assistant(Some("old".to_string()), Vec::new()),
            Message::user("finish the task"),
        ]);
        let result = session.run_turn("continue", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "recovered");
        assert!(session.messages().iter().any(|message| {
            message
                .content
                .as_deref()
                .unwrap_or("")
                .contains("SUMMARY AFTER OVERFLOW")
        }));
    }

    #[tokio::test]
    async fn injects_plan_and_mode_reminders() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: "step done".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "mode done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session
            .run_turn_with(
                "do step",
                TurnOptions {
                    plan_step: Some(1),
                    ..TurnOptions::default()
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        session.set_approval_mode(ApprovalMode::Plan);
        session.run_turn("switch mode", &mut |_| {}).await.unwrap();
        let all = session
            .messages()
            .iter()
            .filter_map(|message| message.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("Plan step 1"));
        assert!(all.contains("approval mode changed"));
    }

    #[tokio::test]
    async fn reminds_when_a_read_file_changed_on_disk() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                tool_calls: vec![ToolCall {
                    id: "read_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: json!({"path": "a.txt"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "read it".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "checked".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.run_turn("read", &mut |_| {}).await.unwrap();
        std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        session.run_turn("check again", &mut |_| {}).await.unwrap();
        let all = session
            .messages()
            .iter()
            .filter_map(|message| message.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("changed on disk since it was read"));
    }

    #[tokio::test]
    async fn pretooluse_hook_blocks_dotenv_edits() {
        let dir = tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                tool_calls: vec![ToolCall {
                    id: "w1".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": ".env", "content": "SECRET=x"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "stopped".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.hooks = crate::config::HooksConfig {
            enabled: true,
            rules: vec![crate::config::HookRule {
                event: HookEvent::PreToolUse,
                matcher: Some("write_file".to_string()),
                kind: "command".to_string(),
                command:
                    "read line; case \"$line\" in *.env*) echo 'refusing .env edits'; exit 2;; esac"
                        .to_string(),
                url: String::new(),
                fail_closed: false,
                headers: Default::default(),
                timeout_secs: 5,
            }],
        };
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.run_turn("write env", &mut |_| {}).await.unwrap();
        assert!(!dir.path().join(".env").exists());
        let all = session
            .messages()
            .iter()
            .filter_map(|message| message.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("blocked by PreToolUse hook"));
        assert!(all.contains("refusing .env edits"));
    }

    #[tokio::test]
    async fn stop_hook_can_force_continuation_with_a_loop_cap() {
        let dir = tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: "first".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "second".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "third".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.hooks = crate::config::HooksConfig {
            enabled: true,
            rules: vec![crate::config::HookRule {
                event: HookEvent::Stop,
                matcher: None,
                kind: "command".to_string(),
                command: "echo 'tests still failing'; exit 2".to_string(),
                url: String::new(),
                fail_closed: false,
                headers: Default::default(),
                timeout_secs: 5,
            }],
        };
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("finish", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "third");
        assert_eq!(result.steps, 3);
    }

    #[tokio::test]
    async fn user_prompt_submit_hook_can_block_a_turn() {
        let dir = tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![]);
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.hooks = crate::config::HooksConfig {
            enabled: true,
            rules: vec![crate::config::HookRule {
                event: HookEvent::UserPromptSubmit,
                matcher: None,
                kind: "command".to_string(),
                command: "echo 'prompt blocked'; exit 2".to_string(),
                url: String::new(),
                fail_closed: false,
                headers: Default::default(),
                timeout_secs: 5,
            }],
        };
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let error = session.run_turn("hello", &mut |_| {}).await.unwrap_err();
        assert!(format!("{error:#}").contains("prompt blocked"));
    }

    #[tokio::test]
    async fn interrupt_stops_a_streaming_turn() {
        struct SlowProvider;

        #[async_trait]
        impl Provider for SlowProvider {
            fn name(&self) -> &str {
                "slow"
            }

            fn base_url(&self) -> &str {
                "http://localhost"
            }

            async fn chat_stream(&self, _request: ChatRequest) -> Result<ProviderStream> {
                let (tx, stream) = ProviderStream::channel(8);
                tokio::spawn(async move {
                    let _ = tx
                        .send(Ok(StreamEvent::TextDelta("partial".to_string())))
                        .await;
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    let _ = tx
                        .send(Ok(StreamEvent::Finished(ChatResponse::default())))
                        .await;
                });
                Ok(stream)
            }

            async fn list_models(&self) -> Result<Vec<String>> {
                Ok(Vec::new())
            }
        }

        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            Arc::new(SlowProvider),
            "slow".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let token = Arc::clone(&session.interrupt);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            token.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let error = session.run_turn("stream", &mut |_| {}).await.unwrap_err();
        assert!(format!("{error:#}").contains("interrupted"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn suggest_mode_denies_mutations_without_an_approver() {
        let provider = ScriptedProvider::new(write_then_finish());
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::Suggest);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let mut events = Vec::new();
        let result = session
            .run_turn("create a.txt", &mut |event| events.push(event))
            .await;

        result.unwrap();
        assert!(!dir.path().join("a.txt").exists());
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::PermissionDenied { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::ToolResult { is_error: true, .. }))
        );
    }

    #[tokio::test]
    async fn full_auto_mode_executes_mutations() {
        let provider = ScriptedProvider::new(write_then_finish());
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let mut events = Vec::new();
        let result = session
            .run_turn("create a.txt", &mut |event| events.push(event))
            .await;

        result.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "x"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::PermissionDenied { .. }))
        );
    }

    fn two_reads_then_finish() -> Vec<ChatResponse> {
        vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "read_1".to_string(),
                        name: "read_file".to_string(),
                        arguments: json!({"path": "a.txt"}).to_string(),
                    },
                    ToolCall {
                        id: "read_2".to_string(),
                        name: "read_file".to_string(),
                        arguments: json!({"path": "b.txt"}).to_string(),
                    },
                ],
                usage: None,
                finish_reason: Some("tool_calls".to_string()),
            },
            ChatResponse {
                content: "finished".to_string(),
                ..ChatResponse::default()
            },
        ]
    }

    #[tokio::test]
    async fn parallel_safe_reads_keep_order_and_record_metadata() {
        let provider = ScriptedProvider::new(two_reads_then_finish());
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "beta\n").unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let mut events = Vec::new();
        session
            .run_turn("read both", &mut |event| events.push(event))
            .await
            .unwrap();

        let results = session.tool_results();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, "read_1");
        assert_eq!(results[1].id, "read_2");
        assert!(results[0].output.contains("alpha"));
        assert!(results[1].output.contains("beta"));
        assert!(!results[0].is_error);
        assert!(results[0].metadata.duration_ms.is_some());
        assert!(results[0].metadata.bytes.unwrap_or(0) > 0);
    }

    #[tokio::test]
    async fn plan_step_approval_gates_mutations() {
        let provider = ScriptedProvider::new(write_then_finish());
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::Suggest);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let mut events = Vec::new();
        let result = session
            .run_turn_with(
                "execute plan step",
                TurnOptions {
                    plan_step: Some(1),
                    ..TurnOptions::default()
                },
                &mut |event| events.push(event),
            )
            .await;

        result.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "x"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::PermissionDenied { .. }))
        );
    }

    fn transcript(session: &AgentSession) -> String {
        session
            .messages()
            .iter()
            .filter_map(|message| message.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn local_profiles_filter_tools_and_tighten_limits() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let session = AgentSession::new(
            Arc::new(NamedProvider("ollama")),
            "qwen3.5:9b".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        assert_eq!(session.profile(), ModelProfile::Local);
        assert!(session.registry().len() <= 12);
        assert!(session.registry().get("git_status").is_none());
        assert!(session.context().max_read_lines <= crate::tools::LOCAL_MAX_READ_LINES);
        assert!(session.context().max_output_bytes <= crate::tools::LOCAL_MAX_OUTPUT_BYTES);
        assert!(!session.system_prompt().contains("Use the task tool"));
    }

    #[tokio::test]
    async fn frontier_profiles_keep_every_tool() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let full = ToolRegistry::with_defaults().len();
        let session = AgentSession::new(
            Arc::new(NamedProvider("anthropic")),
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        assert_eq!(session.profile(), ModelProfile::Full);
        assert_eq!(session.registry().len(), full);
    }

    #[tokio::test]
    async fn explicit_profiles_override_the_provider() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.model_profile = ModelProfile::Full;
        let session = AgentSession::new(
            Arc::new(NamedProvider("ollama")),
            "qwen3.5:9b".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        assert_eq!(session.profile(), ModelProfile::Full);
        assert!(session.registry().get("git_status").is_some());
    }

    #[tokio::test]
    async fn switching_providers_recomputes_the_profile() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            Arc::new(NamedProvider("ollama")),
            "qwen3.5:9b".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        assert_eq!(session.profile(), ModelProfile::Local);
        assert!(session.context().max_read_lines <= crate::tools::LOCAL_MAX_READ_LINES);

        session.set_provider(Arc::new(NamedProvider("anthropic")), "claude");
        assert_eq!(session.profile(), ModelProfile::Full);
        assert!(session.registry().get("git_status").is_some());
        assert_eq!(
            session.context().max_read_lines,
            config.tools.max_read_lines
        );

        session.set_provider(Arc::new(NamedProvider("ollama")), "qwen3.5:9b");
        assert_eq!(session.profile(), ModelProfile::Local);
        assert!(session.registry().get("git_status").is_none());
        assert_eq!(
            session.context().max_read_lines,
            config
                .tools
                .max_read_lines
                .min(crate::tools::LOCAL_MAX_READ_LINES)
        );
    }

    #[tokio::test]
    async fn short_circuits_repeated_calls_and_stops_on_no_progress() {
        let mut responses = Vec::new();
        for index in 0..3 {
            responses.push(ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: format!("call_{index}"),
                    name: "read_file".to_string(),
                    arguments: r#"{"path":"missing.txt"}"#.to_string(),
                }],
                ..ChatResponse::default()
            });
        }
        responses.push(ChatResponse {
            content: "done".to_string(),
            ..ChatResponse::default()
        });
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.no_progress_stop = 3;
        let mut session = AgentSession::new(
            ScriptedProvider::new(responses),
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("read it", &mut |_| {}).await.unwrap();
        assert_eq!(result.stop_reason, StopReason::NoProgress);
        assert_eq!(result.text, "done");
        let all = transcript(&session);
        assert!(all.contains("already executed"), "{all}");
    }

    #[tokio::test]
    async fn auto_verifies_after_edits_for_small_profiles() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "write_1".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "a.txt", "content": "x"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done again".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.verify_command = Some("false".to_string());
        config.general.verify_retries = 0;
        config.general.self_critique = false;
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("write it", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "done again");
        let all = transcript(&session);
        assert!(
            all.contains("Automatic verification `false` FAILED"),
            "{all}"
        );
        assert!(
            all.contains("unfinished") || all.contains("verification failed"),
            "{all}"
        );
    }

    #[tokio::test]
    async fn auto_verify_can_be_disabled() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "write_1".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "a.txt", "content": "x"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.model_profile = ModelProfile::Full;
        config.general.auto_verify = false;
        config.general.verify_command = Some("false".to_string());
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.run_turn("write it", &mut |_| {}).await.unwrap();
        assert!(!transcript(&session).contains("Automatic verification"));
    }

    #[tokio::test]
    async fn failed_edits_get_a_tool_specific_playbook() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "edit_1".to_string(),
                    name: "edit_file".to_string(),
                    arguments: json!({
                        "path": "a.txt",
                        "old_string": "not present",
                        "new_string": "x"
                    })
                    .to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.run_turn("edit it", &mut |_| {}).await.unwrap();
        let all = transcript(&session);
        assert!(all.contains("old_string must match exactly"), "{all}");
    }

    #[tokio::test]
    async fn pending_todos_trigger_a_bounded_continuation() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "finished".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "final answer".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        ctx.todos
            .lock()
            .unwrap()
            .push(crate::tools::todo::TodoItem {
                content: "finish the migration".to_string(),
                status: "pending".to_string(),
                active_form: None,
            });
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        assert_eq!(
            session.pending_todos(),
            vec!["finish the migration".to_string()]
        );
        assert_ne!(session.profile(), ModelProfile::Full);
        let result = session.run_turn("do it", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "final answer");
        assert!(transcript(&session).contains("unfinished todos"));
    }

    #[test]
    fn calibrates_compaction_for_small_windows() {
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.context_window = 8_192;
        let (after, keep) = calibrate_compaction(
            &config,
            "openai",
            "gpt-4.1",
            ModelProfile::Core,
            120_000,
            12,
        );
        assert!(after < 120_000, "{after}");
        assert_eq!(keep, 6);

        let (after, keep) =
            calibrate_compaction(&config, "openai", "gpt-4.1", ModelProfile::Core, 50_000, 4);
        assert_eq!(after, 50_000);
        assert_eq!(keep, 4);
    }

    #[tokio::test]
    async fn local_prompts_include_the_repo_map_when_cached() {
        let dir = tempdir().unwrap();
        let cache = crate::context::repo_map::cache_path(dir.path());
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        let map = palicode_context::RepoMap {
            version: palicode_context::CACHE_VERSION,
            root: dir.path().display().to_string(),
            head: None,
            generated_at: 0,
            files: vec![palicode_context::FileEntry {
                path: "src/lib.rs".to_string(),
                language: "rust".to_string(),
                mtime: 0,
                size: 1,
                centrality: 1,
                symbols: vec![palicode_context::Symbol {
                    name: "run".to_string(),
                    kind: palicode_context::SymbolKind::Function,
                    start_line: 1,
                    end_line: 2,
                    signature: None,
                }],
                imports: Vec::new(),
                calls: Vec::new(),
            }],
        };
        std::fs::write(&cache, serde_json::to_vec(&map).unwrap()).unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let local = AgentSession::new(
            Arc::new(NamedProvider("ollama")),
            "qwen3.5:9b".to_string(),
            ToolRegistry::with_defaults(),
            ctx.clone(),
            &config,
        );
        assert!(local.system_prompt().contains("<repo_map>"));
        assert!(local.system_prompt().contains("fn run"));

        let mut full_config = config.clone();
        full_config.general.model_profile = ModelProfile::Full;
        let full = AgentSession::new(
            Arc::new(NamedProvider("anthropic")),
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &full_config,
        );
        assert!(!full.system_prompt().contains("<repo_map>"));
    }

    #[tokio::test]
    async fn switching_to_plan_agent_keeps_full_toolset_and_preserves_history() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            Arc::new(NamedProvider("anthropic")),
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.import_messages(vec![
            Message::user("earlier task"),
            Message::assistant(Some("working".to_string()), Vec::new()),
        ]);
        let before = session.messages().len();
        session.set_primary_agent_by_name("plan").unwrap();
        assert_eq!(session.active_agent(), Some("plan"));
        // The plan agent keeps the full toolset and the session approval mode,
        // exactly like OpenCode; only file edits are gated.
        assert_eq!(session.approval_mode(), ApprovalMode::FullAuto);
        assert!(session.registry().get("run_shell").is_some());
        assert!(session.registry().get("write_file").is_some());
        assert_eq!(session.messages().len(), before);
        assert!(session.system_prompt().contains("plan agent"));
    }

    #[tokio::test]
    async fn primary_agents_keep_base_rules_and_append_their_role() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            Arc::new(NamedProvider("anthropic")),
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.set_primary_agent_by_name("plan").unwrap();
        let plan = session.system_prompt().to_string();
        assert!(plan.contains("Never invent file contents"));
        assert!(plan.contains("plan agent"));
        // The full profile keeps the task tool, so the matching rules stay.
        assert!(plan.contains("Use the task tool"));
        assert!(plan.contains("Use task_dag"));
        assert!(plan.contains("Use ask_user"));

        session.set_primary_agent_by_name("build").unwrap();
        let build = session.system_prompt().to_string();
        assert!(build.contains("Never invent file contents"));
        assert!(build.contains("You are the build agent"));
        assert!(!build.contains("You are the plan agent"));
    }

    fn write_editor_definition(dir: &Path) {
        std::fs::create_dir_all(dir.join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.join(".palicode/agents/editor.md"),
            "---\ndescription: Editor\ntools: [write_file]\n---\nYou edit files.",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn delegating_a_mutating_agent_is_not_treated_as_read_only() {
        let dir = tempdir().unwrap();
        write_editor_definition(dir.path());
        let mut config = test_config(ApprovalMode::Suggest);
        config.project_trusted = true;
        let ctx = context(dir.path());
        let mut session = AgentSession::new(
            Arc::new(NamedProvider("anthropic")),
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.reload_agents();
        assert!(session.delegation_is_mutating("task", &json!({"agent": "editor"})));
        // The anonymous default subagent is read-only research.
        assert!(!session.delegation_is_mutating("task", &json!({})));
        assert!(!session.delegation_is_mutating("task", &json!({"agent": "explore"})));
        assert!(!session.delegation_is_mutating("task_dag", &json!({})));
    }

    #[tokio::test]
    async fn suggest_mode_asks_before_delegating_a_mutating_agent() {
        let dir = tempdir().unwrap();
        write_editor_definition(dir.path());
        let mut config = test_config(ApprovalMode::Suggest);
        config.project_trusted = true;
        let ctx = context(dir.path());
        let provider = ScriptedProvider::named(
            "anthropic",
            vec![
                ChatResponse {
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "delegate".to_string(),
                        name: "task".to_string(),
                        arguments: json!({
                            "description": "delegate",
                            "prompt": "write something",
                            "agent": "editor",
                        })
                        .to_string(),
                    }],
                    ..ChatResponse::default()
                },
                ChatResponse {
                    content: "noted".to_string(),
                    ..ChatResponse::default()
                },
            ],
        );
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.reload_agents();
        session
            .run_turn("have the editor write something", &mut |_| {})
            .await
            .unwrap();
        let text = transcript(&session);
        // Suggest mode cannot prompt, so the delegation must be denied rather
        // than silently spawning an editing child.
        assert!(
            text.to_ascii_lowercase().contains("permission denied"),
            "expected a permission denial, got: {text}"
        );
        assert!(!text.contains("delegated coding agent"));
    }

    #[tokio::test]
    async fn full_auto_allows_delegating_a_mutating_agent() {
        let dir = tempdir().unwrap();
        write_editor_definition(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.project_trusted = true;
        let ctx = context(dir.path());
        let provider = ScriptedProvider::named(
            "anthropic",
            vec![
                ChatResponse {
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "delegate".to_string(),
                        name: "task".to_string(),
                        arguments: json!({
                            "description": "delegate",
                            "prompt": "write something",
                            "agent": "editor",
                        })
                        .to_string(),
                    }],
                    ..ChatResponse::default()
                },
                ChatResponse {
                    content: "child done".to_string(),
                    ..ChatResponse::default()
                },
                ChatResponse {
                    content: "noted".to_string(),
                    ..ChatResponse::default()
                },
            ],
        );
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.reload_agents();
        session
            .run_turn("have the editor write something", &mut |_| {})
            .await
            .unwrap();
        let text = transcript(&session);
        assert!(
            text.contains("Subagent 'delegate' finished"),
            "the child should have run, got: {text}"
        );
    }

    struct NotifyingRunner {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl NotifyingRunner {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl crate::tools::task::SubagentRunner for NotifyingRunner {
        async fn run(
            &self,
            _request: crate::tools::task::SubagentRequest,
        ) -> anyhow::Result<crate::tools::task::SubagentOutput> {
            bail!("not used in this test")
        }

        fn take_notifications(&self) -> Vec<String> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            // The second drain happens at the natural end of the first turn.
            if call == 1 {
                vec!["background agent 'worker' (agent_1) finished: report".to_string()]
            } else {
                Vec::new()
            }
        }
    }

    #[tokio::test]
    async fn the_turn_loop_compacts_proactively() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.compact_after_chars = 1_000;
        config.general.compact_keep_messages = 2;
        // The first response feeds the compaction call, the second is the
        // turn's answer.
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: "PROACTIVE SUMMARY".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "step answer".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.import_messages(vec![
            Message::system("system"),
            Message::user("a".repeat(400)),
            Message::assistant(Some("b".repeat(400)), Vec::new()),
            Message::user("c".repeat(400)),
            Message::assistant(Some("d".repeat(400)), Vec::new()),
        ]);
        let result = session.run_turn("go", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "step answer");
        let text = transcript(&session);
        assert!(
            text.contains("PROACTIVE SUMMARY"),
            "the turn loop must compact before the context overflows, got: {text}"
        );
    }

    #[tokio::test]
    async fn finished_background_agents_continue_the_turn() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: "waiting".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "handled the background result".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.ctx.subagent = Some(NotifyingRunner::new());
        let result = session
            .run_turn("start the worker", &mut |_| {})
            .await
            .unwrap();
        assert_eq!(result.text, "handled the background result");
        let text = transcript(&session);
        assert!(
            text.contains("background agent 'worker'"),
            "the notification must reach the model, got: {text}"
        );
    }

    #[tokio::test]
    async fn plan_agent_writes_only_the_plan_file() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "plan_write".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({
                        "path": ".palicode/PLAN.md",
                        "content": "# Plan\n1. Do the thing."
                    })
                    .to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "planned".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.set_primary_agent_by_name("plan").unwrap();
        session.run_turn("plan it", &mut |_| {}).await.unwrap();
        let plan_path = dir.path().join(".palicode/PLAN.md");
        assert!(plan_path.exists());
        let saved = std::fs::read_to_string(plan_path).unwrap();
        assert!(saved.contains("Do the thing"));
    }

    #[tokio::test]
    async fn plan_agent_cannot_write_other_files() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "escape".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "other.txt", "content": "nope"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "blocked".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.set_primary_agent_by_name("plan").unwrap();
        session.run_turn("plan it", &mut |_| {}).await.unwrap();
        assert!(!dir.path().join("other.txt").exists());
        assert!(transcript(&session).contains("plan agent cannot edit project files"));
    }

    #[tokio::test]
    async fn plan_agent_cannot_edit_with_symbol_tools() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "symbol_escape".to_string(),
                    name: "replace_symbol".to_string(),
                    arguments: json!({
                        "path": "other.txt",
                        "symbol": "foo",
                        "new_text": "nope"
                    })
                    .to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "blocked".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.set_primary_agent_by_name("plan").unwrap();
        assert!(session.registry().get("replace_symbol").is_some());
        assert!(session.write_allowed("replace_symbol", &json!({"path": ".palicode/PLAN.md"})));
        assert!(!session.write_allowed("replace_symbol", &json!({"path": "other.txt"})));
        assert!(!session.write_allowed("insert_after_symbol", &json!({"path": "other.txt"})));
        session.run_turn("plan it", &mut |_| {}).await.unwrap();
        assert!(!dir.path().join("other.txt").exists());
        let all = transcript(&session);
        assert!(
            all.contains("plan agent cannot edit project files"),
            "{all}"
        );
    }

    #[tokio::test]
    async fn reload_memory_keeps_context_sections() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/conventions.md"),
            "Always run the formatter.",
        )
        .unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            Arc::new(NamedProvider("anthropic")),
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        assert!(session.system_prompt().contains("<conventions>"));
        session.reload_memory();
        assert!(
            session.system_prompt().contains("<conventions>"),
            "reload must not drop conventions"
        );
        assert!(
            session
                .system_prompt()
                .contains("Always run the formatter.")
        );
    }

    #[tokio::test]
    async fn plan_parent_propagates_edit_policy_to_delegated_runner() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/agents/writer.md"),
            "---\ndescription: Writes files\ntools: [write_file]\n---\nYou are a delegated writer.",
        )
        .unwrap();
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "escape".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "other.txt", "content": "nope"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "plan_write".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": ".palicode/PLAN.md", "content": "# Plan"})
                        .to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.model_profile = ModelProfile::Full;
        let mut session = AgentSession::new(
            provider,
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            context(dir.path()),
            &config,
        );
        session.set_primary_agent_by_name("plan").unwrap();
        let runner = session
            .context()
            .subagent
            .clone()
            .expect("task runner should be installed for a plan session");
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
    async fn unknown_primary_agents_are_rejected_with_a_list() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            Arc::new(NamedProvider("anthropic")),
            "claude".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let error = session.set_primary_agent_by_name("missing").unwrap_err();
        assert!(format!("{error:#}").contains("primary agents"));
    }

    #[tokio::test]
    async fn self_critique_feeds_issues_back() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "write_1".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "a.txt", "content": "x"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "Issue: the change has no test coverage.".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "fixed".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("write it", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "fixed");
        let all = transcript(&session);
        assert!(all.contains("Self-review found issues"), "{all}");
        assert!(all.contains("no test coverage"), "{all}");
    }

    #[tokio::test]
    async fn self_critique_accepts_ok_without_continuing() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "write_1".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "a.txt", "content": "x"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "OK".to_string(),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "should not be used".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("write it", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "done");
        assert!(!transcript(&session).contains("Self-review found issues"));
    }

    #[tokio::test]
    async fn token_budget_stops_the_turn() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "write_1".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "a.txt", "content": "x"}).to_string(),
                }],
                usage: Some(crate::provider::Usage {
                    prompt_tokens: 20,
                    completion_tokens: 0,
                    total_tokens: 20,
                    ..crate::provider::Usage::default()
                }),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.max_turn_tokens = 5;
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("write it", &mut |_| {}).await.unwrap();
        assert_eq!(result.stop_reason, StopReason::TokenCap);
        assert_eq!(result.text, "done");
    }

    #[tokio::test]
    async fn unlimited_steps_reach_the_final_answer() {
        let mut responses = Vec::new();
        for index in 0..40 {
            responses.push(ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: format!("call_{index}"),
                    name: "read_file".to_string(),
                    arguments: json!({"path": format!("missing-{index}.txt")}).to_string(),
                }],
                ..ChatResponse::default()
            });
        }
        responses.push(ChatResponse {
            content: "done after forty".to_string(),
            ..ChatResponse::default()
        });
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut config = test_config(ApprovalMode::FullAuto);
        config.general.no_progress_warn = 0;
        config.general.no_progress_stop = 0;
        config.general.max_steps = 0;
        let mut session = AgentSession::new(
            ScriptedProvider::new(responses),
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("read many", &mut |_| {}).await.unwrap();
        assert_eq!(result.steps, 41);
        assert_eq!(result.text, "done after forty");
        assert_eq!(result.stop_reason, StopReason::Completed);
    }

    #[tokio::test]
    async fn empty_response_gets_a_final_answer() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".to_string()),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "final answer".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("hello", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "final answer");
        assert_eq!(result.stop_reason, StopReason::EmptyResponse);
    }

    #[tokio::test]
    async fn truncated_reasoning_retries_then_answers() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: Vec::new(),
                finish_reason: Some("length".to_string()),
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "recovered".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        let result = session.run_turn("think", &mut |_| {}).await.unwrap();
        assert_eq!(result.text, "recovered");
    }

    #[test]
    fn canonical_signatures_ignore_json_key_order() {
        let left = ToolCall {
            id: "a".to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"path":"a.txt","limit":2}"#.to_string(),
        };
        let right = ToolCall {
            id: "b".to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"limit":2,"path":"a.txt"}"#.to_string(),
        };
        assert_eq!(
            canonical_tool_signature(&left),
            canonical_tool_signature(&right)
        );
    }

    #[test]
    fn question_intent_is_detected() {
        assert!(looks_like_question("what is a good TUI feature?"));
        assert!(looks_like_question("Explain how plan mode works"));
        assert!(!looks_like_question("fix the failing test"));
        assert!(!looks_like_question("/mode plan"));
    }

    #[tokio::test]
    async fn scope_guard_flags_edits_outside_the_plan_step() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "write_1".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({"path": "other.txt", "content": "x"}).to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session
            .run_turn_with(
                "do the step",
                TurnOptions {
                    plan_step: Some(1),
                    scope_files: vec!["src/lib.rs".to_string()],
                    ..TurnOptions::default()
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        assert!(transcript(&session).contains("Scope guard"));
    }

    #[tokio::test]
    async fn repairs_malformed_tool_calls() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello from the file\n").unwrap();
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "raed_file".to_string(),
                    arguments: "{path: 'a.txt'}".to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "done".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.run_turn("read a.txt", &mut |_| {}).await.unwrap();

        let all = transcript(&session);
        assert!(all.contains("[args repaired]"), "{all}");
        assert!(all.contains("hello from the file"), "{all}");
        assert!(all.contains("corrected tool 'raed_file'"), "{all}");
        assert!(all.contains("quoted bare object keys"), "{all}");
    }

    #[tokio::test]
    async fn valid_tool_calls_are_not_annotated() {
        let provider = ScriptedProvider::new(write_then_finish());
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.run_turn("write a.txt", &mut |_| {}).await.unwrap();
        assert!(!transcript(&session).contains("[args repaired]"));
    }

    #[tokio::test]
    async fn unknown_tools_get_actionable_suggestions() {
        let provider = ScriptedProvider::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "make_coffee".to_string(),
                    arguments: "{}".to_string(),
                }],
                ..ChatResponse::default()
            },
            ChatResponse {
                content: "could not".to_string(),
                ..ChatResponse::default()
            },
        ]);
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let config = test_config(ApprovalMode::FullAuto);
        let mut session = AgentSession::new(
            provider,
            "scripted".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        );
        session.run_turn("do something", &mut |_| {}).await.unwrap();
        let all = transcript(&session);
        assert!(all.contains("unknown tool 'make_coffee'"), "{all}");
        assert!(all.contains("did you mean"), "{all}");
    }
}
