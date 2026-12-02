//! Background multi-session manager used by `palicode dashboard`.
//!
//! Each session owns an `AgentSession` in its own task. Prompts sent while the
//! session is busy accumulate in a queue and run in order. Status, queue depth,
//! turns, and the latest activity are exposed as snapshots for the dashboard.

use crate::agent::{AgentEvent, AgentSession, CheckpointSink};
use crate::config::{ApprovalMode, Config};
use crate::provider::{self, Message, Provider};
use crate::state::{SESSION_IDLE, SessionRecord, StateStore, now_epoch};
use crate::tools::{ToolContext, ToolRegistry};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{RwLock, broadcast, mpsc};

const EVENT_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Idle,
    Running,
    Failed,
    Stopped,
}

impl fmt::Display for SessionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SessionStatus::Idle => "idle",
            SessionStatus::Running => "running",
            SessionStatus::Failed => "failed",
            SessionStatus::Stopped => "stopped",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalStatus {
    Active,
    Complete,
    Paused,
    Exhausted,
}

impl fmt::Display for GoalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GoalStatus::Active => "active",
            GoalStatus::Complete => "complete",
            GoalStatus::Paused => "paused",
            GoalStatus::Exhausted => "exhausted",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalSnapshot {
    pub objective: String,
    pub rounds: usize,
    pub max_rounds: usize,
    pub status: GoalStatus,
}

#[derive(Debug, Clone)]
struct GoalState {
    objective: String,
    rounds: usize,
    max_rounds: usize,
    status: GoalStatus,
}

impl GoalState {
    fn snapshot(&self) -> GoalSnapshot {
        GoalSnapshot {
            objective: self.objective.clone(),
            rounds: self.rounds,
            max_rounds: self.max_rounds,
            status: self.status,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnSnapshot {
    pub text: String,
    pub turns: usize,
    pub steps: usize,
    pub tool_calls: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub model: String,
    pub cwd: String,
    pub agent: String,
    pub status: SessionStatus,
    pub queue: usize,
    pub turns: usize,
    pub last_activity: String,
    pub created_at: i64,
    pub goal: Option<GoalSnapshot>,
    pub last_turn: Option<TurnSnapshot>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    Changed(String),
    Error { id: String, message: String },
}

#[derive(Debug, Clone, Default)]
pub struct NewSessionOptions {
    pub title: Option<String>,
    pub cwd: Option<PathBuf>,
    /// Override the system prompt for a newly created session.
    pub system_prompt: Option<String>,
    /// Resume an existing durable session instead of creating a new one.
    pub resume_id: Option<String>,
    pub approval_mode: Option<ApprovalMode>,
}

struct SessionShared {
    title: RwLock<String>,
    agent: RwLock<String>,
    status: RwLock<SessionStatus>,
    queue: AtomicUsize,
    turns: AtomicUsize,
    last_activity: RwLock<String>,
    goal: RwLock<Option<GoalState>>,
    last_turn: RwLock<Option<TurnSnapshot>>,
}

pub struct ManagedSession {
    pub id: String,
    pub provider: String,
    pub model: String,
    pub cwd: String,
    pub created_at: i64,
    shared: Arc<SessionShared>,
    interrupt: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<SessionCommand>,
    store: Option<StateStore>,
}

impl ManagedSession {
    async fn snapshot(&self) -> SessionSnapshot {
        let flags = self
            .store
            .as_ref()
            .and_then(|store| store.session_flags(&self.id).ok())
            .unwrap_or_default();
        SessionSnapshot {
            id: self.id.clone(),
            title: self.shared.title.read().await.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            cwd: self.cwd.clone(),
            agent: self.shared.agent.read().await.clone(),
            status: *self.shared.status.read().await,
            queue: self.shared.queue.load(Ordering::Relaxed),
            turns: self.shared.turns.load(Ordering::Relaxed),
            last_activity: self.shared.last_activity.read().await.clone(),
            created_at: self.created_at,
            goal: self
                .shared
                .goal
                .read()
                .await
                .as_ref()
                .map(GoalState::snapshot),
            last_turn: self.shared.last_turn.read().await.clone(),
            pinned: flags.pinned,
            archived: flags.archived,
        }
    }
}

enum SessionCommand {
    Prompt(String),
    SetAgent(String),
    Stop,
}

pub struct SessionManager {
    config: Arc<Config>,
    base_ctx: ToolContext,
    provider: Arc<dyn Provider>,
    model: String,
    store: Option<StateStore>,
    sessions: RwLock<HashMap<String, Arc<ManagedSession>>>,
    events: broadcast::Sender<SessionEvent>,
    next_title: AtomicUsize,
}

impl SessionManager {
    pub fn new(
        config: Config,
        base_ctx: ToolContext,
        provider: Arc<dyn Provider>,
        model: String,
        store: Option<StateStore>,
    ) -> Self {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            config: Arc::new(config),
            base_ctx,
            provider,
            model,
            store,
            sessions: RwLock::new(HashMap::new()),
            events,
            next_title: AtomicUsize::new(1),
        }
    }

    pub async fn from_config(
        config: Config,
        base_ctx: ToolContext,
        provider_name: Option<&str>,
        model: Option<&str>,
    ) -> Result<Self> {
        let resolved = provider::resolve(&config, provider_name, model).await?;
        let store = StateStore::open().ok();
        Ok(Self::new(
            config,
            base_ctx,
            resolved.provider,
            resolved.model,
            store,
        ))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    pub async fn list(&self) -> Vec<SessionSnapshot> {
        let sessions = self.sessions.read().await;
        let mut snapshots = Vec::with_capacity(sessions.len());
        for session in sessions.values() {
            snapshots.push(session.snapshot().await);
        }
        snapshots.sort_by(|left, right| {
            right
                .pinned
                .cmp(&left.pinned)
                .then(left.created_at.cmp(&right.created_at))
        });
        snapshots
    }

    pub async fn get(&self, id: &str) -> Option<SessionSnapshot> {
        let session = self.sessions.read().await.get(id).cloned()?;
        Some(session.snapshot().await)
    }

    /// Wait until a session has completed more than `after_turns` turns.
    pub async fn wait_for_turn(
        &self,
        id: &str,
        after_turns: usize,
        timeout: std::time::Duration,
    ) -> Result<SessionSnapshot> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let snapshot = self
                .get(id)
                .await
                .with_context(|| format!("unknown session '{id}'"))?;
            if snapshot.turns > after_turns {
                return Ok(snapshot);
            }
            if snapshot.status == SessionStatus::Failed {
                bail!("session '{id}' turn failed: {}", snapshot.last_activity);
            }
            if snapshot.status == SessionStatus::Stopped {
                bail!("session '{id}' stopped before completing the turn");
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("timed out waiting for session '{id}'");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    pub async fn create_session(&self, options: NewSessionOptions) -> Result<SessionSnapshot> {
        let (id, title, cwd, created_at, messages) = if let Some(resume_id) = &options.resume_id {
            let store = self
                .store
                .as_ref()
                .context("durable state is unavailable; cannot resume a session")?;
            let record = store
                .get_session(resume_id)?
                .with_context(|| format!("unknown session '{resume_id}'"))?;
            let messages = store.load_messages(resume_id)?;
            (
                record.id,
                options.title.unwrap_or(record.title),
                options.cwd.unwrap_or_else(|| PathBuf::from(&record.cwd)),
                record.created_at,
                messages,
            )
        } else {
            let title = options.title.unwrap_or_else(|| {
                let index = self.next_title.fetch_add(1, Ordering::Relaxed);
                format!("Session {index}")
            });
            let cwd = options.cwd.unwrap_or_else(|| self.base_ctx.cwd.clone());
            let now = now_epoch();
            let id = uuid::Uuid::new_v4().to_string();
            if let Some(store) = &self.store {
                store.insert_session(&SessionRecord {
                    id: id.clone(),
                    title: title.clone(),
                    provider: self.provider.name().to_string(),
                    model: self.model.clone(),
                    cwd: cwd.display().to_string(),
                    status: SESSION_IDLE.to_string(),
                    turns: 0,
                    created_at: now,
                    updated_at: now,
                })?;
            }
            (id, title, cwd, now, Vec::new())
        };

        let mut session_config = (*self.config).clone();
        if let Some(mode) = options.approval_mode {
            session_config.general.approval_mode = mode;
        }
        let session_config = Arc::new(session_config);
        let ctx = self.context_for(&cwd)?;
        let mut session = AgentSession::new(
            Arc::clone(&self.provider),
            self.model.clone(),
            ToolRegistry::for_config_at(&session_config, &ctx.cwd),
            ctx.clone(),
            &session_config,
        );
        session.set_session_id(&id);
        if let Some(prompt) = options
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
        {
            session.set_system_prompt(prompt.to_string());
        }
        if !messages.is_empty() {
            session.import_messages(messages);
        }
        if let Some(store) = &self.store {
            session.set_telemetry_store(store.clone());
            if let Ok(Some(saved)) = store.session_agent(&id)
                && session.active_agent() != Some(saved.as_str())
            {
                let _ = session.set_primary_agent_by_name(&saved);
            }
        }
        let agent = session.active_agent().unwrap_or("build").to_string();

        let shared = Arc::new(SessionShared {
            title: RwLock::new(title.clone()),
            agent: RwLock::new(agent),
            status: RwLock::new(SessionStatus::Idle),
            queue: AtomicUsize::new(0),
            turns: AtomicUsize::new(
                self.store
                    .as_ref()
                    .and_then(|store| store.get_session(&id).ok().flatten())
                    .map(|record| record.turns)
                    .unwrap_or(0),
            ),
            last_activity: RwLock::new("waiting for a prompt".to_string()),
            goal: RwLock::new(None),
            last_turn: RwLock::new(None),
        });
        let interrupt = Arc::new(AtomicBool::new(false));
        session.set_interrupt_token(interrupt.clone());
        if let Some(store) = &self.store {
            let writer = crate::state::checkpoint::CheckpointWriter::spawn(store.clone());
            writer.prime(&id);
            session.set_checkpoint_sink(Arc::new(StoreCheckpoint {
                writer,
                session_id: id.clone(),
            }));
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let handle = Arc::new(ManagedSession {
            id: id.clone(),
            provider: self.provider.name().to_string(),
            model: self.model.clone(),
            cwd: cwd.display().to_string(),
            created_at,
            shared: Arc::clone(&shared),
            interrupt: Arc::clone(&interrupt),
            tx,
            store: self.store.clone(),
        });
        self.sessions
            .write()
            .await
            .insert(id.clone(), Arc::clone(&handle));
        let _ = self.events.send(SessionEvent::Changed(id.clone()));

        let task_shared = Arc::clone(&shared);
        let events = self.events.clone();
        let store = self.store.clone();
        let title = title.clone();
        tokio::spawn(async move {
            run_session(
                session,
                id,
                rx,
                task_shared,
                interrupt,
                events,
                store,
                title,
            )
            .await;
        });

        Ok(handle.snapshot().await)
    }

    pub async fn enqueue(&self, id: &str, prompt: impl Into<String>) -> Result<()> {
        let prompt = prompt.into();
        if prompt.trim().is_empty() {
            bail!("prompt must not be empty");
        }
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        session.shared.queue.fetch_add(1, Ordering::SeqCst);
        if *session.shared.status.read().await != SessionStatus::Running {
            *session.shared.status.write().await = SessionStatus::Idle;
        }
        if session.tx.send(SessionCommand::Prompt(prompt)).is_err() {
            session.shared.queue.fetch_sub(1, Ordering::SeqCst);
            bail!("session '{id}' is stopped");
        }
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    /// Switch the primary agent for a background session.
    pub async fn set_agent(&self, id: &str, name: &str) -> Result<()> {
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        if session
            .tx
            .send(SessionCommand::SetAgent(name.to_string()))
            .is_err()
        {
            bail!("session '{id}' is stopped");
        }
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    pub async fn interrupt(&self, id: &str) -> Result<()> {
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        session.interrupt.store(true, Ordering::SeqCst);
        if let Some(goal) = session.shared.goal.write().await.as_mut()
            && goal.status == GoalStatus::Active
        {
            goal.status = GoalStatus::Paused;
        }
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    pub async fn set_goal(&self, id: &str, objective: &str, max_rounds: usize) -> Result<()> {
        let objective = objective.trim();
        if objective.is_empty() {
            bail!("goal objective must not be empty");
        }
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        let max_rounds = max_rounds.clamp(1, 50);
        *session.shared.goal.write().await = Some(GoalState {
            objective: objective.to_string(),
            rounds: 0,
            max_rounds,
            status: GoalStatus::Active,
        });
        let prompt = format!(
            "Goal: {objective}\n\nWork toward this goal one verifiable step at a time. \
             Do not stop early. When the goal is complete and verified, reply with \
             GOAL_COMPLETE on its own line and summarize the evidence."
        );
        self.enqueue(id, prompt).await
    }

    pub async fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        let store = self
            .store
            .as_ref()
            .context("durable state is unavailable")?;
        store.set_session_pinned(id, pinned)?;
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    pub async fn set_archived(&self, id: &str, archived: bool) -> Result<()> {
        let store = self
            .store
            .as_ref()
            .context("durable state is unavailable")?;
        store.set_session_archived(id, archived)?;
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    pub async fn rename(&self, id: &str, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            bail!("session title must not be empty");
        }
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        *session.shared.title.write().await = title.to_string();
        if let Some(store) = &self.store {
            let turns = session.shared.turns.load(Ordering::Relaxed);
            store.update_session_meta(id, title, turns)?;
        }
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    pub async fn pause_goal(&self, id: &str) -> Result<()> {
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        if let Some(goal) = session.shared.goal.write().await.as_mut()
            && goal.status == GoalStatus::Active
        {
            goal.status = GoalStatus::Paused;
            *session.shared.last_activity.write().await = "goal paused".to_string();
        }
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    pub async fn resume_goal(&self, id: &str) -> Result<()> {
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        let objective = {
            let mut guard = session.shared.goal.write().await;
            let goal = guard.as_mut().context("session has no goal")?;
            if goal.status != GoalStatus::Paused {
                bail!("goal is not paused");
            }
            goal.status = GoalStatus::Active;
            goal.objective.clone()
        };
        self.enqueue(
            id,
            format!(
                "Resume the goal: {objective}\n\nTake the next verifiable step and report evidence."
            ),
        )
        .await
    }

    pub async fn stop_goal(&self, id: &str) -> Result<()> {
        let _ = self.interrupt(id).await;
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        *session.shared.goal.write().await = None;
        *session.shared.last_activity.write().await = "goal stopped".to_string();
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    pub async fn clear_goal(&self, id: &str) -> Result<()> {
        let session = self
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown session '{id}'"))?;
        *session.shared.goal.write().await = None;
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    pub async fn remove(&self, id: &str) -> Result<()> {
        let session = self
            .sessions
            .write()
            .await
            .remove(id)
            .with_context(|| format!("unknown session '{id}'"))?;
        session.interrupt.store(true, Ordering::SeqCst);
        let _ = session.tx.send(SessionCommand::Stop);
        let _ = self.events.send(SessionEvent::Changed(id.to_string()));
        Ok(())
    }

    fn context_for(&self, cwd: &PathBuf) -> Result<ToolContext> {
        if cwd == &self.base_ctx.cwd {
            return Ok(self.base_ctx.clone());
        }
        ToolContext::from_config_full(
            cwd,
            &self.config.tools,
            &self.config.web,
            &self.config.lsp,
            &self.config.sandbox,
            &self.config.mcp,
            self.config.project_trusted,
        )
    }
}

struct StoreCheckpoint {
    writer: Arc<crate::state::checkpoint::CheckpointWriter>,
    session_id: String,
}

impl CheckpointSink for StoreCheckpoint {
    fn checkpoint(&self, messages: &[Message], kind: &str) {
        self.writer.enqueue(&self.session_id, messages, kind);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    mut session: AgentSession,
    id: String,
    mut rx: mpsc::UnboundedReceiver<SessionCommand>,
    shared: Arc<SessionShared>,
    interrupt: Arc<AtomicBool>,
    events: broadcast::Sender<SessionEvent>,
    store: Option<StateStore>,
    title: String,
) {
    let mut next_prompt: Option<String> = None;
    loop {
        let command = if let Some(prompt) = next_prompt.take() {
            SessionCommand::Prompt(prompt)
        } else {
            match rx.recv().await {
                Some(command) => command,
                None => break,
            }
        };
        match command {
            SessionCommand::Prompt(prompt) => {
                let _ = shared
                    .queue
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |queue| {
                        Some(queue.saturating_sub(1))
                    });
                *shared.status.write().await = SessionStatus::Running;
                *shared.last_activity.write().await =
                    format!("running: {}", crate::util::text::one_line(&prompt, 100));
                interrupt.store(false, Ordering::SeqCst);
                let _ = events.send(SessionEvent::Changed(id.clone()));

                let activity = Arc::clone(&shared);
                let mut emit = move |event: AgentEvent| match event {
                    AgentEvent::TextDelta(text) => {
                        if let Ok(mut activity) = activity.last_activity.try_write() {
                            *activity = crate::util::text::one_line(&text, 100);
                        }
                    }
                    AgentEvent::ToolCall { name, .. } => {
                        if let Ok(mut activity) = activity.last_activity.try_write() {
                            *activity = format!("tool: {name}");
                        }
                    }
                    AgentEvent::Status(text) => {
                        if let Ok(mut activity) = activity.last_activity.try_write() {
                            *activity = text;
                        }
                    }
                    AgentEvent::PermissionDenied { tool, reason } => {
                        if let Ok(mut activity) = activity.last_activity.try_write() {
                            *activity = format!("permission denied: {tool} ({reason})");
                        }
                    }
                    _ => {}
                };
                let result = session.run_turn(&prompt, &mut emit).await;
                match result {
                    Ok(turn) => {
                        let turns = shared.turns.fetch_add(1, Ordering::Relaxed) + 1;
                        *shared.status.write().await = SessionStatus::Idle;
                        *shared.last_activity.write().await = if turn.text.trim().is_empty() {
                            "turn finished".to_string()
                        } else {
                            crate::util::text::one_line(&turn.text, 160)
                        };
                        if let Some(store) = &store {
                            let _ = store.update_session_meta(&id, &title, turns);
                        }
                        *shared.last_turn.write().await = Some(TurnSnapshot {
                            text: turn.text.clone(),
                            turns,
                            steps: turn.steps,
                            tool_calls: turn.tool_calls,
                            prompt_tokens: session.total_prompt_tokens(),
                            completion_tokens: session.total_completion_tokens(),
                            cost_usd: session.cost_usd(),
                        });

                        // A goal is a sequence of normal turns. A completion
                        // claim is not trusted until the configured verify
                        // command passes.
                        let goal_active = shared
                            .goal
                            .read()
                            .await
                            .as_ref()
                            .is_some_and(|goal| goal.status == GoalStatus::Active);
                        let claims_complete = turn.text.trim_start().starts_with("GOAL_COMPLETE");
                        let mut verified = true;
                        let mut verify_failure = None;
                        if goal_active
                            && claims_complete
                            && let Some(result) = session.run_verify().await
                        {
                            match result {
                                Ok(outcome) => {
                                    verified = outcome.success;
                                    if !outcome.success {
                                        verify_failure = Some(outcome.detail.clone());
                                    }
                                    *shared.last_activity.write().await = format!(
                                        "goal verification: {}",
                                        if outcome.success { "passed" } else { "FAILED" }
                                    );
                                }
                                Err(err) => {
                                    verified = false;
                                    verify_failure = Some(format!("{err:#}"));
                                }
                            }
                        }

                        let mut goal_guard = shared.goal.write().await;
                        if let Some(goal) = goal_guard.as_mut()
                            && goal.status == GoalStatus::Active
                        {
                            goal.rounds += 1;
                            if claims_complete && verified {
                                goal.status = GoalStatus::Complete;
                                *shared.last_activity.write().await = "goal complete".to_string();
                            } else if goal.rounds >= goal.max_rounds {
                                goal.status = GoalStatus::Exhausted;
                                *shared.last_activity.write().await =
                                    "goal round limit reached".to_string();
                            } else {
                                let objective = goal.objective.clone();
                                let round = goal.rounds + 1;
                                let max = goal.max_rounds;
                                let evidence = verify_failure
                                    .as_deref()
                                    .map(|detail| {
                                        format!(
                                            "\n\nThe verify command failed; fix it before claiming completion:\n{}",
                                            crate::util::text::truncate_middle(detail, 2_000)
                                        )
                                    })
                                    .unwrap_or_default();
                                next_prompt = Some(format!(
                                    "Continue toward the goal: {objective}\n\n\
                                     This is round {round}/{max}. Take the next verifiable step, \
                                     run the relevant verification, and keep going.{evidence}\n\
                                     When the goal is complete and verified, reply with GOAL_COMPLETE \
                                     on its own line and summarize the evidence."
                                ));
                            }
                        }
                        drop(goal_guard);
                        let _ = events.send(SessionEvent::Changed(id.clone()));
                    }
                    Err(err) => {
                        *shared.status.write().await = SessionStatus::Failed;
                        *shared.last_activity.write().await = format!("{err:#}");
                        if let Some(goal) = shared.goal.write().await.as_mut()
                            && goal.status == GoalStatus::Active
                        {
                            goal.status = GoalStatus::Paused;
                        }
                        let _ = events.send(SessionEvent::Error {
                            id: id.clone(),
                            message: format!("{err:#}"),
                        });
                    }
                }
                interrupt.store(false, Ordering::SeqCst);
            }
            SessionCommand::SetAgent(name) => match session.set_primary_agent_by_name(&name) {
                Ok(()) => {
                    let active = session.active_agent().unwrap_or("build").to_string();
                    *shared.agent.write().await = active.clone();
                    if let Some(store) = &store {
                        let _ = store.set_session_agent(&id, &active);
                    }
                    let _ = events.send(SessionEvent::Changed(id.clone()));
                }
                Err(err) => {
                    let _ = events.send(SessionEvent::Error {
                        id: id.clone(),
                        message: format!("{err:#}"),
                    });
                }
            },
            SessionCommand::Stop => {
                session.finish().await;
                *shared.status.write().await = SessionStatus::Stopped;
                let _ = events.send(SessionEvent::Changed(id.clone()));
                break;
            }
        }
    }
    *shared.status.write().await = SessionStatus::Stopped;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::types::ProviderStream;
    use crate::provider::{ChatRequest, ChatResponse, StreamEvent};
    use crate::state::StateStore;
    use async_trait::async_trait;
    use tempfile::tempdir;
    use tokio::time::{Duration, sleep, timeout};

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
                content: format!("reply: {prompt}"),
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

    #[tokio::test]
    async fn queues_prompts_and_runs_them_in_order() {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let config = Config {
            general: crate::config::GeneralConfig {
                approval_mode: ApprovalMode::FullAuto,
                ..crate::config::GeneralConfig::default()
            },
            ..Config::default()
        };
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let manager = SessionManager::new(
            config,
            ctx,
            Arc::new(EchoProvider),
            "echo".to_string(),
            Some(store.clone()),
        );
        let session = manager
            .create_session(NewSessionOptions {
                cwd: Some(dir.path().to_path_buf()),
                approval_mode: Some(ApprovalMode::FullAuto),
                ..NewSessionOptions::default()
            })
            .await
            .unwrap();

        manager.enqueue(&session.id, "first").await.unwrap();
        manager.enqueue(&session.id, "second").await.unwrap();
        manager.enqueue(&session.id, "third").await.unwrap();

        timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = manager.get(&session.id).await.unwrap();
                if snapshot.turns >= 3 && snapshot.queue == 0 {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("turns did not finish");

        let snapshot = manager.get(&session.id).await.unwrap();
        assert_eq!(snapshot.status, SessionStatus::Idle);
        assert_eq!(snapshot.turns, 3);
        assert_eq!(snapshot.queue, 0);
        assert!(snapshot.last_activity.contains("reply: third"));

        let messages = store.load_messages(&session.id).unwrap();
        let users: Vec<_> = messages
            .iter()
            .filter(|message| message.role == crate::provider::types::Role::User)
            .filter_map(|message| message.content.as_deref())
            .collect();
        assert_eq!(users, vec!["first", "second", "third"]);
    }

    struct CompleteProvider;

    #[async_trait]
    impl Provider for CompleteProvider {
        fn name(&self) -> &str {
            "complete"
        }

        fn base_url(&self) -> &str {
            "http://localhost"
        }

        async fn chat_stream(&self, _request: ChatRequest) -> Result<ProviderStream> {
            let response = ChatResponse {
                content: "GOAL_COMPLETE\nverified by the test suite".to_string(),
                ..ChatResponse::default()
            };
            let (tx, stream) = ProviderStream::channel(4);
            tx.send(Ok(StreamEvent::Finished(response))).await.unwrap();
            drop(tx);
            Ok(stream)
        }

        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec!["complete".to_string()])
        }
    }

    async fn wait_for_goal(
        manager: &SessionManager,
        id: &str,
        expected: GoalStatus,
    ) -> SessionSnapshot {
        timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = manager.get(id).await.unwrap();
                if snapshot
                    .goal
                    .as_ref()
                    .is_some_and(|goal| goal.status == expected)
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("goal did not reach the expected state");
        manager.get(id).await.unwrap()
    }

    #[tokio::test]
    async fn goal_runs_until_round_limit_then_exhausts() {
        let dir = tempdir().unwrap();
        let config = Config {
            general: crate::config::GeneralConfig {
                approval_mode: ApprovalMode::FullAuto,
                ..crate::config::GeneralConfig::default()
            },
            ..Config::default()
        };
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let manager = SessionManager::new(
            config,
            ctx,
            Arc::new(EchoProvider),
            "echo".to_string(),
            None,
        );
        let session = manager
            .create_session(NewSessionOptions {
                cwd: Some(dir.path().to_path_buf()),
                ..NewSessionOptions::default()
            })
            .await
            .unwrap();
        manager
            .set_goal(&session.id, "fix the parser", 3)
            .await
            .unwrap();
        let snapshot = wait_for_goal(&manager, &session.id, GoalStatus::Exhausted).await;
        assert_eq!(snapshot.turns, 3);
        assert_eq!(snapshot.goal.as_ref().unwrap().rounds, 3);
    }

    #[tokio::test]
    async fn goal_stops_when_model_reports_completion() {
        let dir = tempdir().unwrap();
        let config = Config {
            general: crate::config::GeneralConfig {
                approval_mode: ApprovalMode::FullAuto,
                ..crate::config::GeneralConfig::default()
            },
            ..Config::default()
        };
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let manager = SessionManager::new(
            config,
            ctx,
            Arc::new(CompleteProvider),
            "complete".to_string(),
            None,
        );
        let session = manager
            .create_session(NewSessionOptions {
                cwd: Some(dir.path().to_path_buf()),
                ..NewSessionOptions::default()
            })
            .await
            .unwrap();
        manager.set_goal(&session.id, "finish", 5).await.unwrap();
        let snapshot = wait_for_goal(&manager, &session.id, GoalStatus::Complete).await;
        assert_eq!(snapshot.turns, 1);
        assert_eq!(snapshot.goal.as_ref().unwrap().rounds, 1);
    }

    struct SlowEchoProvider;

    #[async_trait]
    impl Provider for SlowEchoProvider {
        fn name(&self) -> &str {
            "slow-echo"
        }
        fn base_url(&self) -> &str {
            "http://localhost"
        }
        async fn chat_stream(&self, request: ChatRequest) -> Result<ProviderStream> {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let prompt = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == crate::provider::types::Role::User)
                .and_then(|message| message.content.as_deref())
                .unwrap_or("");
            let response = ChatResponse {
                content: format!("reply: {prompt}"),
                ..ChatResponse::default()
            };
            let (tx, stream) = ProviderStream::channel(4);
            tx.send(Ok(StreamEvent::Finished(response))).await.unwrap();
            drop(tx);
            Ok(stream)
        }
        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec!["slow-echo".to_string()])
        }
    }

    #[tokio::test]
    async fn goals_can_be_paused_resumed_and_stopped() {
        let dir = tempdir().unwrap();
        let config = Config {
            general: crate::config::GeneralConfig {
                approval_mode: ApprovalMode::FullAuto,
                ..crate::config::GeneralConfig::default()
            },
            ..Config::default()
        };
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let manager = SessionManager::new(
            config,
            ctx,
            Arc::new(SlowEchoProvider),
            "slow-echo".to_string(),
            None,
        );
        let session = manager
            .create_session(NewSessionOptions {
                cwd: Some(dir.path().to_path_buf()),
                ..NewSessionOptions::default()
            })
            .await
            .unwrap();
        manager
            .set_goal(&session.id, "keep going", 100)
            .await
            .unwrap();
        manager
            .wait_for_turn(&session.id, 0, Duration::from_secs(2))
            .await
            .unwrap();
        manager.pause_goal(&session.id).await.unwrap();
        let paused = manager.get(&session.id).await.unwrap();
        assert_eq!(
            paused.goal.as_ref().map(|goal| goal.status),
            Some(GoalStatus::Paused)
        );
        manager.resume_goal(&session.id).await.unwrap();
        let resumed = manager.get(&session.id).await.unwrap();
        assert_eq!(
            resumed.goal.as_ref().map(|goal| goal.status),
            Some(GoalStatus::Active)
        );
        manager.stop_goal(&session.id).await.unwrap();
        let stopped = manager.get(&session.id).await.unwrap();
        assert!(stopped.goal.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_completion_claim_is_rejected_when_verification_fails() {
        let dir = tempdir().unwrap();
        let config = Config {
            general: crate::config::GeneralConfig {
                approval_mode: ApprovalMode::FullAuto,
                verify_command: Some("false".to_string()),
                ..crate::config::GeneralConfig::default()
            },
            ..Config::default()
        };
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let manager = SessionManager::new(
            config,
            ctx,
            Arc::new(CompleteProvider),
            "complete".to_string(),
            None,
        );
        let session = manager
            .create_session(NewSessionOptions {
                cwd: Some(dir.path().to_path_buf()),
                ..NewSessionOptions::default()
            })
            .await
            .unwrap();
        manager.set_goal(&session.id, "finish", 2).await.unwrap();
        let snapshot = wait_for_goal(&manager, &session.id, GoalStatus::Exhausted).await;
        assert_eq!(snapshot.goal.as_ref().unwrap().rounds, 2);
    }

    struct FailProvider;

    #[async_trait]
    impl Provider for FailProvider {
        fn name(&self) -> &str {
            "fail"
        }
        fn base_url(&self) -> &str {
            "http://localhost"
        }
        async fn chat_stream(&self, _request: ChatRequest) -> Result<ProviderStream> {
            anyhow::bail!("mock provider failure")
        }
        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec!["fail".to_string()])
        }
    }

    #[tokio::test]
    async fn waiting_for_a_failed_turn_returns_the_error() {
        let dir = tempdir().unwrap();
        let config = Config {
            general: crate::config::GeneralConfig {
                approval_mode: ApprovalMode::FullAuto,
                ..crate::config::GeneralConfig::default()
            },
            ..Config::default()
        };
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let manager = SessionManager::new(
            config,
            ctx,
            Arc::new(FailProvider),
            "fail".to_string(),
            None,
        );
        let session = manager
            .create_session(NewSessionOptions {
                cwd: Some(dir.path().to_path_buf()),
                ..NewSessionOptions::default()
            })
            .await
            .unwrap();
        let before = session.turns;
        manager.enqueue(&session.id, "fail please").await.unwrap();
        let error = manager
            .wait_for_turn(&session.id, before, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("turn failed"));
    }

    #[tokio::test]
    async fn multiple_sessions_run_independently() {
        let dir = tempdir().unwrap();
        let config = Config {
            general: crate::config::GeneralConfig {
                approval_mode: ApprovalMode::FullAuto,
                ..crate::config::GeneralConfig::default()
            },
            ..Config::default()
        };
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let manager = SessionManager::new(
            config,
            ctx,
            Arc::new(EchoProvider),
            "echo".to_string(),
            None,
        );
        let first = manager
            .create_session(NewSessionOptions {
                cwd: Some(dir.path().to_path_buf()),
                ..NewSessionOptions::default()
            })
            .await
            .unwrap();
        let second = manager
            .create_session(NewSessionOptions {
                cwd: Some(dir.path().to_path_buf()),
                ..NewSessionOptions::default()
            })
            .await
            .unwrap();
        assert_ne!(first.id, second.id);

        manager.enqueue(&first.id, "alpha").await.unwrap();
        manager.enqueue(&second.id, "beta").await.unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                let sessions = manager.list().await;
                if sessions.iter().all(|session| session.turns >= 1) {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("sessions did not finish");

        let sessions = manager.list().await;
        assert_eq!(sessions.len(), 2);
        assert!(
            sessions
                .iter()
                .all(|session| session.status == SessionStatus::Idle)
        );
    }
}
