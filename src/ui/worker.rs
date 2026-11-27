//! Agent worker: owns the session and communicates with the TUI via channels.

use crate::agent::executor::{self, PlanOutcome};
use crate::agent::plan::Plan;
use crate::agent::{AgentEvent, AgentSession, CheckpointSink};
use crate::approval::{
    ApprovalRequest, ApprovalResponse, Approver, Asker, QuestionAnswer, QuestionRequest,
};
use crate::config::{ApprovalMode, Config};
use crate::event::Event;
use crate::provider::{self, Message};
use crate::state::StateStore;
use crate::state::checkpoint::CheckpointWriter;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::warn;

#[derive(Debug)]
pub enum AgentCommand {
    Submit(String),
    RunCustom {
        name: String,
        arguments: String,
    },
    RunSkill {
        name: String,
        arguments: String,
    },
    LocalShell(String),
    GeneratePlan(String),
    ExecutePlan {
        plan: Plan,
        selected: Vec<usize>,
    },
    SetModel(String),
    SetProvider(String),
    SetProviderModel {
        provider: String,
        model: String,
    },
    ListAllModels,
    SetMode(ApprovalMode),
    SetAgent(String),
    SetEffort(Option<String>),
    ClearHistory,
    InitMemory {
        force: bool,
    },
    ShowMemory,
    ShowContext,
    ShowHooks,
    ShowCommands,
    ShowSkills,
    ShowAgents,
    ShowProcesses,
    RefreshStatusLine,
    Reload,
    Shutdown,
    Compact(Option<String>),
    AddNote(String),
    Rewind(usize),
    Undo(usize),
    Redo,
    Trust,
    NewSession(String),
    SwitchSession(String),
    DeleteSession(String),
    /// Replace the conversation with persisted history after the TUI is up.
    Hydrate(Vec<Message>),
    FlushCheckpoints,
}

#[derive(Debug, Clone)]
pub struct ModelGroup {
    pub provider: String,
    pub models: Vec<String>,
    pub error: Option<String>,
    pub has_credentials: bool,
}

pub enum UiMessage {
    Agent(AgentEvent),
    Bus(Event),
    Approval {
        request: ApprovalRequest,
        reply: oneshot::Sender<ApprovalResponse>,
    },
    Question {
        request: QuestionRequest,
        reply: oneshot::Sender<QuestionAnswer>,
    },
    ModelGroups {
        current_provider: String,
        current_model: String,
        groups: Vec<ModelGroup>,
    },
    ModelChanged {
        provider: String,
        model: String,
    },
    ProviderChanged {
        provider: String,
        model: String,
    },
    ModeChanged(ApprovalMode),
    Status(String),
    StatusLine(Option<String>),
    ToolProgress {
        id: String,
        tail: String,
    },
    Error(String),
    TurnFinished,
    PlanFinished(PlanOutcome),
    /// Persisted history finished loading in the background.
    Hydrated {
        messages: Vec<Message>,
        plan: Option<Plan>,
        recovered: Option<String>,
    },
    /// The `@` file index is ready.
    MentionsLoaded(Vec<String>),
    /// A background provider probe finished; used to warm the model picker.
    ModelsLoaded {
        provider: String,
        model: String,
        groups: Vec<ModelGroup>,
    },
    /// The active primary agent changed.
    AgentChanged {
        name: String,
        model: String,
        mode: ApprovalMode,
    },
}

struct StateCheckpointer {
    writer: Arc<CheckpointWriter>,
    session_id: Arc<Mutex<String>>,
}

impl CheckpointSink for StateCheckpointer {
    fn checkpoint(&self, messages: &[Message], kind: &str) {
        let session_id = self
            .session_id
            .lock()
            .map(|id| id.clone())
            .unwrap_or_else(|_| "default".to_string());
        self.writer.enqueue(&session_id, messages, kind);
    }
}

fn set_session_id(shared: &Arc<Mutex<String>>, id: &str) {
    if let Ok(mut current) = shared.lock() {
        *current = id.to_string();
    }
}

pub fn spawn(
    mut session: AgentSession,
    config: Config,
    store: Option<StateStore>,
    initial_session: String,
    commands: mpsc::UnboundedReceiver<AgentCommand>,
    ui: mpsc::UnboundedSender<UiMessage>,
) -> tokio::task::JoinHandle<()> {
    session.set_session_id(&initial_session);
    if let Some(store) = &store
        && let Ok(Some(agent)) = store.session_agent(&initial_session)
        && session.active_agent() != Some(agent.as_str())
    {
        let _ = session.set_primary_agent_by_name(&agent);
    }
    let session_id = Arc::new(Mutex::new(initial_session.clone()));
    let mut checkpoints = None;
    if let Some(store) = &store {
        let writer = CheckpointWriter::spawn(store.clone());
        writer.prime(&initial_session);
        session.set_checkpoint_sink(Arc::new(StateCheckpointer {
            writer: Arc::clone(&writer),
            session_id: Arc::clone(&session_id),
        }));
        checkpoints = Some(writer);
    }
    session.set_approver(Arc::new(TuiApprover { tx: ui.clone() }));
    session.set_asker(Arc::new(TuiAsker { tx: ui.clone() }));
    tokio::spawn(async move {
        run(
            session,
            config,
            store,
            initial_session,
            session_id,
            commands,
            ui,
            checkpoints,
        )
        .await;
    })
}

struct TuiApprover {
    tx: mpsc::UnboundedSender<UiMessage>,
}

#[async_trait]
impl Approver for TuiApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Result<ApprovalResponse> {
        let (reply, response) = oneshot::channel();
        self.tx
            .send(UiMessage::Approval {
                request: request.clone(),
                reply,
            })
            .map_err(|_| anyhow!("UI closed"))?;
        response
            .await
            .map_err(|_| anyhow!("UI closed while waiting for approval"))
    }
}

struct TuiAsker {
    tx: mpsc::UnboundedSender<UiMessage>,
}

#[async_trait]
impl Asker for TuiAsker {
    async fn ask(&self, request: &QuestionRequest) -> Result<QuestionAnswer> {
        let (reply, answer) = oneshot::channel();
        self.tx
            .send(UiMessage::Question {
                request: request.clone(),
                reply,
            })
            .map_err(|_| anyhow!("UI closed"))?;
        answer
            .await
            .map_err(|_| anyhow!("UI closed while waiting for the answer"))
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    mut session: AgentSession,
    config: Config,
    store: Option<StateStore>,
    initial_session: String,
    session_id: Arc<Mutex<String>>,
    mut commands: mpsc::UnboundedReceiver<AgentCommand>,
    ui: mpsc::UnboundedSender<UiMessage>,
    checkpoints: Option<Arc<CheckpointWriter>>,
) {
    let mut sessions: HashMap<String, Vec<Message>> = HashMap::new();
    let mut current_session = initial_session;
    let mut bus_rx = session.bus().subscribe();
    let bus_tx = ui.clone();
    let bus_task = tokio::spawn(async move {
        loop {
            match bus_rx.recv().await {
                Ok(event) => {
                    if matches!(event, Event::Agent(_)) {
                        continue;
                    }
                    if bus_tx.send(UiMessage::Bus(event)).is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    while let Some(command) = commands.recv().await {
        match command {
            AgentCommand::Submit(prompt) => {
                match run_turn(&mut session, &prompt, &ui).await {
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                    Ok(_result) => {
                        capture_turn_memory(&store, &session, &session_id, &prompt);
                        match session.maybe_compact().await {
                            Ok(true) => {
                                session
                                    .bus()
                                    .publish(Event::Status("context compacted".to_string()));
                            }
                            Ok(false) => {}
                            Err(err) => {
                                warn!(error = %err, "context compaction failed");
                            }
                        }
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::RunCustom { name, arguments } => {
                let Some(command) = session.commands().get(&name).cloned() else {
                    let _ = ui.send(UiMessage::Error(format!("unknown custom command /{name}")));
                    let _ = ui.send(UiMessage::TurnFinished);
                    continue;
                };
                let cwd = session.context().cwd.clone();
                let shell = session.context().shell.clone();
                match session
                    .commands()
                    .expand(&command, &arguments, &cwd, &shell)
                    .await
                {
                    Ok(expanded) => {
                        let tx = ui.clone();
                        let mut sink = move |event: AgentEvent| {
                            let _ = tx.send(UiMessage::Agent(event));
                        };
                        let options = crate::agent::TurnOptions {
                            allowed_tools: expanded.allowed_tools,
                            ..Default::default()
                        };
                        if let Err(err) = session
                            .run_turn_with(&expanded.prompt, options, &mut sink)
                            .await
                        {
                            let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                            let _ = ui.send(UiMessage::TurnFinished);
                            continue;
                        }
                        if let Err(err) = session.maybe_compact().await {
                            warn!(error = %err, "context compaction failed");
                        }
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::RunSkill { name, arguments } => {
                let Some((skill, _)) = session.lookup_skill(&name) else {
                    let _ = ui.send(UiMessage::Error(format!("unknown skill /{name}")));
                    let _ = ui.send(UiMessage::TurnFinished);
                    continue;
                };
                let tx = ui.clone();
                let mut sink = move |event: AgentEvent| {
                    let _ = tx.send(UiMessage::Agent(event));
                };
                if let Err(err) = session.run_skill(skill, &arguments, &mut sink).await {
                    let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                } else if let Err(err) = session.maybe_compact().await {
                    warn!(error = %err, "context compaction failed");
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::LocalShell(command) => {
                let output = crate::tools::shell_state::run_capture(
                    &session.context().shell,
                    &command,
                    &session.context().cwd,
                    std::time::Duration::from_secs(30),
                )
                .await;
                let message = match output {
                    Ok((stdout, stderr, code)) => format!(
                        "! {command}\n{}{}{}",
                        stdout.trim_end(),
                        if stderr.trim().is_empty() {
                            String::new()
                        } else {
                            format!("\n-- stderr --\n{}", stderr.trim_end())
                        },
                        code.map(|code| format!("\n[exit {code}]"))
                            .unwrap_or_default()
                    ),
                    Err(err) => format!("! {command}\nERROR: {err:#}"),
                };
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(message)));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::GeneratePlan(task) => {
                let _ = ui.send(UiMessage::Status("planning…".to_string()));
                let tools = session.registry().names();
                let context = session.plan_context();
                let cwd = session.context().cwd.clone();
                match session
                    .planner()
                    .create_with_context(&task, &cwd, &tools, &context)
                    .await
                {
                    Ok(plan) => {
                        if let Some(store) = &store
                            && let Err(err) = store.save_plan(&current_session, &plan)
                        {
                            warn!(error = %err, "cannot persist plan");
                        }
                        session.bus().publish(Event::Plan(plan));
                    }
                    Err(err) => {
                        let message = format!("planning failed: {err:#}");
                        session.bus().publish(Event::Error(message.clone()));
                        let _ = ui.send(UiMessage::Error(message));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::ExecutePlan { mut plan, selected } => {
                // A plan is executed by the writable build agent. Otherwise a
                // plan started in Plan mode would be denied every edit.
                if session.approval_mode() == ApprovalMode::Plan
                    || session.active_agent() != Some("build")
                {
                    let _ = session.set_primary_agent_by_name("build");
                    let build_mode = match config.general.approval_mode {
                        ApprovalMode::Plan | ApprovalMode::DontAsk => ApprovalMode::AutoEdit,
                        mode => mode,
                    };
                    session.set_approval_mode(build_mode);
                    let _ = ui.send(UiMessage::AgentChanged {
                        name: "build".to_string(),
                        model: session.model().to_string(),
                        mode: session.approval_mode(),
                    });
                }
                let tx = ui.clone();
                let mut sink = move |event: AgentEvent| {
                    let _ = tx.send(UiMessage::Agent(event));
                };
                match executor::execute_plan(&mut session, &mut plan, &selected, &mut sink).await {
                    Ok(outcome) => {
                        if let Some(store) = &store
                            && let Err(err) = store.save_plan(&current_session, &plan)
                        {
                            warn!(error = %err, "cannot persist plan status");
                        }
                        match session.maybe_compact().await {
                            Ok(true) => session
                                .bus()
                                .publish(Event::Status("context compacted".to_string())),
                            Ok(false) => {}
                            Err(err) => {
                                warn!(error = %err, "context compaction failed");
                            }
                        }
                        let _ = ui.send(UiMessage::PlanFinished(outcome));
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::SetModel(model) => {
                session.set_model(model.clone());
                let _ = ui.send(UiMessage::ModelChanged {
                    provider: session.provider().name().to_string(),
                    model,
                });
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::SetProvider(name) => {
                match provider::resolve(&config, Some(&name), None).await {
                    Ok(resolved) => {
                        let model = resolved.model.clone();
                        let provider = resolved.provider.name().to_string();
                        session.set_provider(resolved.provider, model.clone());
                        let _ = ui.send(UiMessage::ProviderChanged {
                            provider: provider.clone(),
                            model,
                        });
                        let _ = ui.send(UiMessage::Status(format!("switched to {provider}")));
                        let _ = ui.send(UiMessage::TurnFinished);
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
            }
            AgentCommand::SetProviderModel { provider, model } => {
                match provider::resolve(&config, Some(&provider), Some(&model)).await {
                    Ok(resolved) => {
                        let provider = resolved.provider.name().to_string();
                        let model = resolved.model;
                        session.set_provider(resolved.provider, model.clone());
                        let _ = ui.send(UiMessage::ProviderChanged { provider, model });
                        let _ = ui.send(UiMessage::TurnFinished);
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
            }
            AgentCommand::ListAllModels => {
                let probes = provider::probe_all(&config).await;
                let groups = probes
                    .into_iter()
                    .map(|probe| {
                        let (models, error) = match probe.result {
                            Ok(models) => (models, None),
                            Err(error) => (Vec::new(), Some(error)),
                        };
                        ModelGroup {
                            provider: probe.name,
                            models,
                            error,
                            has_credentials: probe.has_credentials,
                        }
                    })
                    .collect();
                let _ = ui.send(UiMessage::ModelGroups {
                    current_provider: session.provider().name().to_string(),
                    current_model: session.model().to_string(),
                    groups,
                });
            }
            AgentCommand::SetMode(mode) => {
                session.set_approval_mode(mode);
                let _ = ui.send(UiMessage::ModeChanged(mode));
            }
            AgentCommand::SetAgent(name) => match session.set_primary_agent_by_name(&name) {
                Ok(()) => {
                    let active = session.active_agent().unwrap_or("build").to_string();
                    if let Some(store) = &store {
                        let _ = store.set_session_agent(&current_session, &active);
                    }
                    let _ = ui.send(UiMessage::AgentChanged {
                        name: active,
                        model: session.model().to_string(),
                        mode: session.approval_mode(),
                    });
                }
                Err(err) => {
                    let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                }
            },
            AgentCommand::SetEffort(effort) => {
                session.set_effort(effort.clone());
                let _ = ui.send(UiMessage::Status(match effort {
                    Some(effort) => format!("reasoning effort: {effort}"),
                    None => "reasoning effort: provider default".to_string(),
                }));
            }
            AgentCommand::ClearHistory => {
                session.reset();
                let _ = ui.send(UiMessage::Status("history cleared".to_string()));
            }
            AgentCommand::InitMemory { force } => {
                let cwd = session.context().cwd.clone();
                match crate::memory::init_memory(&cwd, force) {
                    Ok(report) => {
                        session.reload_memory();
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(format!(
                            "Wrote {} ({} bytes). Project memory reloaded.",
                            report.path.display(),
                            report.bytes
                        ))));
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::ShowMemory => {
                let cwd = session.context().cwd.display().to_string();
                let mut text = session.memory().summary();
                if let Some(store) = &store
                    && let Ok(pending) = store.list_memory_candidates(&cwd, Some("pending"))
                    && !pending.is_empty()
                {
                    text.push_str("\n\nPending memory candidates (/memory merge [id|all]):\n");
                    for candidate in pending {
                        text.push_str(&format!(
                            "  [{}] ({}) {}\n",
                            candidate.id, candidate.kind, candidate.content
                        ));
                    }
                }
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(text)));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::ShowContext => {
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                    session.context_report(),
                )));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::ShowHooks => {
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                    session.hooks_summary(),
                )));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::ShowCommands => {
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                    session.commands_summary(),
                )));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::RefreshStatusLine => {
                let line = if let Some(command) = &config.output.status_line_command {
                    crate::tools::shell_state::run_capture(
                        &session.context().shell,
                        command,
                        &session.context().cwd,
                        std::time::Duration::from_secs(5),
                    )
                    .await
                    .ok()
                    .map(|(stdout, _, _)| stdout.lines().next().unwrap_or("").trim().to_string())
                    .filter(|line| !line.is_empty())
                } else {
                    None
                };
                let _ = ui.send(UiMessage::StatusLine(line));
            }
            AgentCommand::ShowSkills => {
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                    session.skills_summary(),
                )));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::ShowAgents => {
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                    session.agents_summary(),
                )));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::ShowProcesses => {
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                    session.context().processes.summary(),
                )));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::Reload => {
                session.reload_memory();
                session.reload_commands();
                session.reload_hooks();
                session.reload_skills();
                session.reload_agents();
                let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                    "Reloaded memory, hooks, commands, skills, and agents.".to_string(),
                )));
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::Compact(instructions) => {
                match session.force_compact(instructions.as_deref()).await {
                    Ok(true) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                            "Context compacted.".to_string(),
                        )));
                    }
                    Ok(false) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                            "Nothing to compact yet.".to_string(),
                        )));
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("compaction failed: {err:#}")));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::AddNote(note) => {
                let cwd = session.context().cwd.clone();
                let project = cwd.display().to_string();
                let session_key = session_id.lock().map(|id| id.clone()).unwrap_or_default();
                if let Some(store) = &store {
                    match store.add_memory_candidate(&project, "note", &note, Some(&session_key)) {
                        Ok(true) => {
                            let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                                "Note queued for review: /memory merge all".to_string(),
                            )));
                        }
                        Ok(false) => {
                            let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                                "That note is already captured.".to_string(),
                            )));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                        }
                    }
                } else {
                    match crate::memory::append_note(&cwd, &note) {
                        Ok(path) => {
                            session.reload_memory();
                            let _ = ui.send(UiMessage::Agent(AgentEvent::Status(format!(
                                "Note saved to {}.",
                                path.display()
                            ))));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                        }
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::Rewind(count) => {
                match session.undo_files(count.max(1)) {
                    Ok(Some(summary)) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(format!(
                            "Rewound file changes from the last turn: {summary}"
                        ))));
                    }
                    Ok(None) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                            "Nothing to rewind: no file history from recent turns".to_string(),
                        )));
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::Undo(count) => {
                match session.undo_files(count) {
                    Ok(Some(summary)) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(format!(
                            "Undid {count} turn(s): {summary}"
                        ))));
                    }
                    Ok(None) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                            "Nothing to undo".to_string(),
                        )));
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::Redo => {
                match session.redo_files() {
                    Ok(Some(summary)) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(format!(
                            "Redid file changes: {summary}"
                        ))));
                    }
                    Ok(None) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(
                            "Nothing to redo".to_string(),
                        )));
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::Trust => {
                let cwd = session.context().cwd.clone();
                match crate::trust::trust(&cwd) {
                    Ok(path) => {
                        let _ = ui.send(UiMessage::Agent(AgentEvent::Status(format!(
                            "Workspace trusted (record: {}). Restart to load project config/rules.",
                            path.display()
                        ))));
                    }
                    Err(err) => {
                        let _ = ui.send(UiMessage::Error(format!("{err:#}")));
                    }
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::NewSession(id) => {
                if let Some(writer) = &checkpoints {
                    writer.flush();
                    writer.prime(&id);
                }
                sessions.insert(current_session.clone(), session.export_messages());
                set_session_id(&session_id, &id);
                session.set_session_id(&id);
                current_session = id;
                session.reset();
                if session.active_agent() != Some("build") {
                    let _ = session.set_primary_agent_by_name("build");
                }
                if let Some(store) = &store {
                    let _ = store.set_session_agent(&current_session, "build");
                }
                let _ = ui.send(UiMessage::AgentChanged {
                    name: session.active_agent().unwrap_or("build").to_string(),
                    model: session.model().to_string(),
                    mode: session.approval_mode(),
                });
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::SwitchSession(id) => {
                if id != current_session {
                    if let Some(writer) = &checkpoints {
                        writer.flush();
                        writer.prime(&id);
                    }
                    sessions.insert(current_session.clone(), session.export_messages());
                    let messages = match sessions.get(&id).cloned() {
                        Some(messages) => Some(messages),
                        None => store
                            .as_ref()
                            .and_then(|store| store.load_messages(&id).ok())
                            .filter(|messages| !messages.is_empty()),
                    };
                    set_session_id(&session_id, &id);
                    session.set_session_id(&id);
                    current_session = id;
                    match messages {
                        Some(messages) => session.load_history(messages),
                        None => session.reset(),
                    }
                    let agent = store
                        .as_ref()
                        .and_then(|store| store.session_agent(&current_session).ok().flatten())
                        .unwrap_or_else(|| "build".to_string());
                    if session.active_agent() != Some(agent.as_str()) {
                        let _ = session.set_primary_agent_by_name(&agent);
                    }
                    let _ = ui.send(UiMessage::AgentChanged {
                        name: session.active_agent().unwrap_or("build").to_string(),
                        model: session.model().to_string(),
                        mode: session.approval_mode(),
                    });
                }
                let _ = ui.send(UiMessage::TurnFinished);
            }
            AgentCommand::Hydrate(messages) => {
                if !messages.is_empty() {
                    session.load_history(messages);
                }
            }
            AgentCommand::FlushCheckpoints => {
                if let Some(writer) = &checkpoints {
                    writer.flush();
                }
            }
            AgentCommand::DeleteSession(id) => {
                if id != current_session {
                    sessions.remove(&id);
                    if let Some(store) = &store
                        && let Err(err) = store.delete_session(&id)
                    {
                        warn!(error = %err, "cannot delete session from state");
                    }
                }
            }
            AgentCommand::Shutdown => break,
        }
    }

    session.finish().await;
    bus_task.abort();
    if let Some(writer) = &checkpoints {
        writer.shutdown();
    }
}

async fn run_turn(
    session: &mut AgentSession,
    prompt: &str,
    ui: &mpsc::UnboundedSender<UiMessage>,
) -> Result<crate::agent::TurnResult> {
    let tx = ui.clone();
    let mut sink = move |event: AgentEvent| {
        let _ = tx.send(UiMessage::Agent(event));
    };
    session.run_turn(prompt, &mut sink).await
}

fn capture_turn_memory(
    store: &Option<StateStore>,
    session: &AgentSession,
    session_id: &Arc<Mutex<String>>,
    prompt: &str,
) {
    let Some(store) = store else {
        return;
    };
    let project = session.context().cwd.display().to_string();
    let session_id = session_id
        .lock()
        .map(|id| id.clone())
        .unwrap_or_else(|_| "default".to_string());
    for fact in crate::autolearn::extract_facts(prompt) {
        let _ = store.add_memory_candidate(&project, fact.kind, &fact.content, Some(&session_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentEvent, AgentSession};
    use crate::config::{ApprovalMode, Config, ToolsConfig};
    use crate::provider::types::{ProviderStream, Role};
    use crate::provider::{ChatRequest, ChatResponse, StreamEvent};
    use crate::state::{SESSION_ACTIVE, SessionRecord, now_epoch};
    use crate::tools::{ToolContext, ToolRegistry};
    use async_trait::async_trait;
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::time::timeout;

    struct EchoProvider;

    #[async_trait]
    impl provider::Provider for EchoProvider {
        fn name(&self) -> &str {
            "echo"
        }

        fn base_url(&self) -> &str {
            "http://localhost"
        }

        async fn chat_stream(&self, request: ChatRequest) -> anyhow::Result<ProviderStream> {
            let users: Vec<&str> = request
                .messages
                .iter()
                .filter(|message| message.role == Role::User)
                .filter_map(|message| message.content.as_deref())
                .collect();
            let response = ChatResponse {
                content: users.join("|"),
                ..ChatResponse::default()
            };
            let (tx, stream) = ProviderStream::channel(4);
            tx.send(Ok(StreamEvent::Finished(response))).await.unwrap();
            drop(tx);
            Ok(stream)
        }

        async fn list_models(&self) -> anyhow::Result<Vec<String>> {
            Ok(vec!["echo".to_string()])
        }
    }

    fn session(dir: &std::path::Path) -> AgentSession {
        let mut config = Config::default();
        config.general.approval_mode = ApprovalMode::FullAuto;
        let ctx = ToolContext::from_config(dir, &ToolsConfig::default()).unwrap();
        AgentSession::new(
            Arc::new(EchoProvider),
            "echo".to_string(),
            ToolRegistry::with_defaults(),
            ctx,
            &config,
        )
    }

    async fn next_turn(rx: &mut mpsc::UnboundedReceiver<UiMessage>) -> String {
        let mut text = String::new();
        loop {
            let message = timeout(Duration::from_secs(3), rx.recv())
                .await
                .expect("worker timed out")
                .expect("worker channel closed");
            match message {
                UiMessage::Agent(AgentEvent::TextDelta(delta)) => text.push_str(&delta),
                UiMessage::TurnFinished => return text,
                _ => {}
            }
        }
    }

    async fn next_agent_change(
        rx: &mut mpsc::UnboundedReceiver<UiMessage>,
    ) -> std::result::Result<String, String> {
        loop {
            let message = timeout(Duration::from_secs(3), rx.recv())
                .await
                .expect("worker timed out")
                .expect("worker channel closed");
            match message {
                UiMessage::AgentChanged { name, .. } => return Ok(name),
                UiMessage::Error(error) => return Err(error),
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn switches_agents_and_persists_the_choice() {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let now = now_epoch();
        store
            .insert_session(&SessionRecord {
                id: "default".to_string(),
                title: "Test".to_string(),
                provider: "echo".to_string(),
                model: "echo".to_string(),
                cwd: dir.path().display().to_string(),
                status: SESSION_ACTIVE.to_string(),
                turns: 0,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let worker = spawn(
            session(dir.path()),
            Config::default(),
            Some(store.clone()),
            "default".to_string(),
            command_rx,
            ui_tx,
        );
        command_tx
            .send(AgentCommand::SetAgent("plan".to_string()))
            .unwrap();
        assert_eq!(next_agent_change(&mut ui_rx).await.unwrap(), "plan");
        assert_eq!(
            store.session_agent("default").unwrap().as_deref(),
            Some("plan")
        );

        command_tx
            .send(AgentCommand::SetAgent("missing".to_string()))
            .unwrap();
        let error = next_agent_change(&mut ui_rx).await.unwrap_err();
        assert!(error.contains("primary agents"), "{error}");
        worker.abort();
    }

    #[tokio::test]
    async fn checkpoints_sessions_to_sqlite() {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let now = now_epoch();
        store
            .insert_session(&SessionRecord {
                id: "default".to_string(),
                title: "Test".to_string(),
                provider: "echo".to_string(),
                model: "echo".to_string(),
                cwd: dir.path().display().to_string(),
                status: SESSION_ACTIVE.to_string(),
                turns: 0,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let config = Config::default();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let shared_id = Arc::new(Mutex::new("default".to_string()));
        let writer = CheckpointWriter::spawn(store.clone());
        let mut session = session(dir.path());
        session.set_checkpoint_sink(Arc::new(StateCheckpointer {
            writer: Arc::clone(&writer),
            session_id: shared_id.clone(),
        }));
        let worker = tokio::spawn(run(
            session,
            config,
            Some(store.clone()),
            "default".to_string(),
            shared_id,
            command_rx,
            ui_tx,
            Some(writer),
        ));

        command_tx
            .send(AgentCommand::Submit("first".to_string()))
            .unwrap();
        assert_eq!(next_turn(&mut ui_rx).await, "first");
        let persisted = store.load_messages("default").unwrap();
        assert!(
            persisted
                .iter()
                .any(|message| message.content.as_deref() == Some("first"))
        );

        command_tx
            .send(AgentCommand::NewSession("s2".to_string()))
            .unwrap();
        let _ = next_turn(&mut ui_rx).await;
        command_tx
            .send(AgentCommand::Submit("second".to_string()))
            .unwrap();
        assert_eq!(next_turn(&mut ui_rx).await, "second");
        command_tx
            .send(AgentCommand::SwitchSession("default".to_string()))
            .unwrap();
        let _ = next_turn(&mut ui_rx).await;
        command_tx
            .send(AgentCommand::Submit("third".to_string()))
            .unwrap();
        assert_eq!(next_turn(&mut ui_rx).await, "first|third");

        let default_messages = store.load_messages("default").unwrap();
        let users: Vec<&str> = default_messages
            .iter()
            .filter(|message| message.role == Role::User)
            .filter_map(|message| message.content.as_deref())
            .collect();
        assert_eq!(users, vec!["first", "third"]);
        let second_messages = store.load_messages("s2").unwrap();
        let second_users: Vec<&str> = second_messages
            .iter()
            .filter(|message| message.role == Role::User)
            .filter_map(|message| message.content.as_deref())
            .collect();
        assert_eq!(second_users, vec!["second"]);
        worker.abort();
    }

    #[tokio::test]
    async fn switches_session_histories() {
        let dir = tempdir().unwrap();
        let config = Config::default();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run(
            session(dir.path()),
            config,
            None,
            "default".to_string(),
            Arc::new(Mutex::new("default".to_string())),
            command_rx,
            ui_tx,
            None,
        ));

        command_tx
            .send(AgentCommand::Submit("first".to_string()))
            .unwrap();
        assert_eq!(next_turn(&mut ui_rx).await, "first");

        command_tx
            .send(AgentCommand::NewSession("s2".to_string()))
            .unwrap();
        let _ = next_turn(&mut ui_rx).await;

        command_tx
            .send(AgentCommand::Submit("second".to_string()))
            .unwrap();
        assert_eq!(next_turn(&mut ui_rx).await, "second");

        command_tx
            .send(AgentCommand::SwitchSession("default".to_string()))
            .unwrap();
        let _ = next_turn(&mut ui_rx).await;

        command_tx
            .send(AgentCommand::Submit("third".to_string()))
            .unwrap();
        assert_eq!(next_turn(&mut ui_rx).await, "first|third");

        worker.abort();
    }
}
