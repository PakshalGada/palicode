//! TUI application state, keybindings, layout, and rendering.

use crate::agent::AgentEvent;
use crate::agent::plan::Plan;
use crate::approval::{ApprovalRequest, ApprovalResponse, QuestionAnswer, QuestionRequest};
use crate::config::{ApprovalMode, Config};
use crate::credentials;
use crate::event::{Event, SubagentState};
use crate::provider::Message;
use crate::share::ShareFormat;
use crate::state::{
    SESSION_ACTIVE, SESSION_IDLE, SessionRecord, StateStore, TaskRecord, now_epoch,
};
use crate::tools::ToolContext;
use crate::ui::agents::AgentPane;
use crate::ui::chat::{ChatItem, ChatState, ReplyStats, ToolLogEntry};
use crate::ui::diff::DiffPane;
use crate::ui::plan::PlanPane;
use crate::ui::theme::{SyntaxEngine, Theme};
use crate::ui::util::{TextInput, display_width, popup_rect, slice_chars, spinner, truncate_chars};
use crate::ui::worker::{AgentCommand, UiMessage};
use crate::util::text::one_line;
use anyhow::{Context, Result};
use crossterm::event::{
    Event as CrosstermEvent, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::HashMap;
use std::io::Stdout;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    Sessions,
    #[default]
    Chat,
    Plan,
    Diff,
    Agents,
}

impl Focus {
    fn next(self) -> Self {
        match self {
            Focus::Sessions => Focus::Chat,
            Focus::Chat => Focus::Diff,
            Focus::Diff => Focus::Plan,
            Focus::Plan => Focus::Agents,
            Focus::Agents => Focus::Sessions,
        }
    }

    fn previous(self) -> Self {
        match self {
            Focus::Sessions => Focus::Agents,
            Focus::Chat => Focus::Sessions,
            Focus::Diff => Focus::Chat,
            Focus::Plan => Focus::Diff,
            Focus::Agents => Focus::Plan,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum MainView {
    #[default]
    Chat,
    Diff,
}

#[derive(Debug, Clone)]
enum Action {
    PlanTask,
    PickModel,
    Settings,
    Sessions,
    NewSession,
    Tasks,
    Focus(Focus),
    ToolLog,
    ToggleDiffMode,
    ToggleTheme,
    Mode(ApprovalMode),
    Provider(String),
    CustomCommand(String),
    Skill(String),
    ClearChat,
    Help,
    Quit,
}

impl Action {
    fn label(&self) -> String {
        match self {
            Action::PlanTask => "Plan a task…".to_string(),
            Action::PickModel => "Switch model…".to_string(),
            Action::Settings => "Settings: OpenCode API key…".to_string(),
            Action::Sessions => "Sessions: switch / new / delete…".to_string(),
            Action::NewSession => "New session".to_string(),
            Action::Tasks => "Tasks: list / switch…".to_string(),
            Action::Focus(focus) => match focus {
                Focus::Sessions => "Focus: sessions".to_string(),
                Focus::Chat => "Focus: chat".to_string(),
                Focus::Plan => "Focus: plan".to_string(),
                Focus::Diff => "Focus: diff".to_string(),
                Focus::Agents => "Focus: agents".to_string(),
            },
            Action::ToolLog => "Open tool log".to_string(),
            Action::ToggleDiffMode => "Diff: toggle unified/split".to_string(),
            Action::ToggleTheme => "Theme: toggle dark/light".to_string(),
            Action::Mode(mode) => format!("Approval mode: {mode}"),
            Action::Provider(name) => format!("Switch provider: {name}"),
            Action::CustomCommand(name) => format!("Command: /{name}"),
            Action::Skill(name) => format!("Skill: /{name}"),
            Action::ClearChat => "Clear conversation".to_string(),
            Action::Help => "Help".to_string(),
            Action::Quit => "Quit".to_string(),
        }
    }

    fn hint(&self) -> &'static str {
        match self {
            Action::PlanTask => "create an editable plan",
            Action::PickModel => "switch provider/model",
            Action::Settings => "save an API key",
            Action::Sessions => "switch, create, or delete sessions",
            Action::NewSession => "start a fresh conversation",
            Action::Tasks => "persisted plan tasks",
            Action::Focus(Focus::Chat) => "j/k scroll",
            Action::Focus(Focus::Plan) => "space approve",
            Action::Focus(Focus::Diff) => "a/r hunks",
            Action::Focus(Focus::Agents) => "enter transcript",
            Action::Focus(Focus::Sessions) => "enter switch",
            Action::ToolLog => "inspect tool calls",
            Action::ToggleDiffMode => "unified/split",
            Action::ToggleTheme => "dark/light",
            Action::Mode(_) => "approval policy",
            Action::Provider(_) => "switch provider",
            Action::CustomCommand(_) => "project/user command",
            Action::Skill(_) => "reusable workflow",
            Action::ClearChat => "clear transcript",
            Action::Help => "keys and paths",
            Action::Quit => "Ctrl+C",
        }
    }
}

struct PaletteState {
    input: TextInput,
    selected: usize,
}

struct MentionState {
    query: String,
    start: usize,
    matches: Vec<String>,
    selected: usize,
}

struct CommandState {
    query: String,
    start: usize,
    entries: Vec<CommandEntry>,
    selected: usize,
}

#[derive(Clone)]
struct CommandEntry {
    insert: String,
    description: String,
}

#[derive(Debug, Clone)]
struct ModelChoice {
    provider: String,
    model: String,
    needs_key: bool,
    current: bool,
}

struct ModelPicker {
    entries: Vec<ModelChoice>,
    errors: Vec<String>,
    input: TextInput,
    selected: usize,
    loading: bool,
    current_provider: String,
    current_model: String,
}

struct ToolsOverlay {
    selected: usize,
}

struct PlanEditState {
    index: usize,
    input: TextInput,
}

struct SettingsState {
    input: TextInput,
    status: Option<(String, Color)>,
}

struct TaskListState {
    tasks: Vec<TaskRecord>,
    selected: usize,
}

struct SessionMeta {
    id: String,
    title: String,
    turns: usize,
    updated: i64,
}

struct SessionUiState {
    chat: ChatState,
    tools: Vec<ToolLogEntry>,
    plan: PlanPane,
    diff: DiffPane,
    agents: AgentPane,
    tokens_in: u64,
    tokens_out: u64,
    cache_read: u64,
    cache_write: u64,
}

impl Default for SessionUiState {
    fn default() -> Self {
        Self {
            chat: ChatState::new(),
            tools: Vec::new(),
            plan: PlanPane::new(),
            diff: DiffPane::new(),
            agents: AgentPane::new(),
            tokens_in: 0,
            tokens_out: 0,
            cache_read: 0,
            cache_write: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LayoutAreas {
    sessions: Rect,
    chat: Rect,
    plan: Rect,
    todos: Rect,
    agents: Rect,
    input: Rect,
    new_session: Rect,
    status: Rect,
}

#[derive(Debug)]
pub struct Bootstrap {
    pub session_id: String,
    pub sessions: Vec<SessionRecord>,
    pub messages: Vec<Message>,
    pub chat: ChatState,
    pub tools: Vec<ToolLogEntry>,
    pub plan: Option<Plan>,
    pub recovered: Option<String>,
}

impl Default for Bootstrap {
    fn default() -> Self {
        Self {
            session_id: "default".to_string(),
            sessions: Vec::new(),
            messages: Vec::new(),
            chat: ChatState::new(),
            tools: Vec::new(),
            plan: None,
            recovered: None,
        }
    }
}

struct ApprovalModal {
    request: ApprovalRequest,
    reply: oneshot::Sender<ApprovalResponse>,
    scroll: u16,
}

struct QuestionModal {
    request: QuestionRequest,
    reply: oneshot::Sender<QuestionAnswer>,
    selected: usize,
    input: TextInput,
}

enum Overlay {
    Help,
    Palette(PaletteState),
    Models(ModelPicker),
    Tools(ToolsOverlay),
    PlanEdit(PlanEditState),
    Settings(SettingsState),
    Tasks(TaskListState),
    Permissions { text: String, scroll: u16 },
    Mentions(MentionState),
    Commands(CommandState),
}

struct Toast {
    text: String,
    color: Color,
    expires: Instant,
}

pub struct App {
    theme: Theme,
    syntax: SyntaxEngine,
    focus: Focus,
    main_view: MainView,
    session_cursor: usize,
    hovered_session: Option<usize>,
    marquee_tick: usize,
    chat_insert: bool,
    chat: ChatState,
    tools: Vec<ToolLogEntry>,
    plan: PlanPane,
    diff: DiffPane,
    agents: AgentPane,
    input: TextInput,
    prompt_history: Vec<String>,
    history_cursor: Option<usize>,
    pastes: Vec<String>,
    paste_counter: usize,
    mention_files: Vec<String>,
    overlay: Option<Overlay>,
    approval: Option<ApprovalModal>,
    question: Option<QuestionModal>,
    toast: Option<Toast>,
    ctx: ToolContext,
    config: Config,
    config_path: std::path::PathBuf,
    custom_commands: crate::commands::CommandRegistry,
    skills: crate::skills::SkillRegistry,
    store: Option<StateStore>,
    agent_tx: UnboundedSender<AgentCommand>,
    ui_rx: UnboundedReceiver<UiMessage>,
    provider: String,
    model: String,
    mode: ApprovalMode,
    effort: Option<String>,
    tokens_in: u64,
    tokens_out: u64,
    cache_read: u64,
    cache_write: u64,
    status_line: Option<String>,
    interrupt: std::sync::Arc<std::sync::atomic::AtomicBool>,
    current_session: String,
    session_meta: Vec<SessionMeta>,
    session_states: HashMap<String, SessionUiState>,
    layout: LayoutAreas,
    turn_started: Option<Instant>,
    last_draw: Instant,
    busy: bool,
    should_quit: bool,
    dirty: bool,
    spinner: usize,
    status_text: String,
    show_sidebar: bool,
    show_rail: bool,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        config_path: std::path::PathBuf,
        ctx: ToolContext,
        provider: String,
        model: String,
        store: Option<StateStore>,
        bootstrap: Bootstrap,
        agent_tx: UnboundedSender<AgentCommand>,
        ui_rx: UnboundedReceiver<UiMessage>,
    ) -> Self {
        let theme = Theme::from_name(&config.general.theme);
        let mode = config.general.approval_mode;
        let effort = config.general.reasoning_effort.clone();
        let mut session_meta: Vec<SessionMeta> = bootstrap
            .sessions
            .iter()
            .map(|session| SessionMeta {
                id: session.id.clone(),
                title: session.title.clone(),
                turns: session.turns,
                updated: session.updated_at,
            })
            .collect();
        if session_meta.is_empty() {
            session_meta.push(SessionMeta {
                id: bootstrap.session_id.clone(),
                title: "New session".to_string(),
                turns: 0,
                updated: now_epoch(),
            });
        }
        if !session_meta
            .iter()
            .any(|meta| meta.id == bootstrap.session_id)
        {
            session_meta.push(SessionMeta {
                id: bootstrap.session_id.clone(),
                title: "Session".to_string(),
                turns: 0,
                updated: now_epoch(),
            });
        }
        let current_session = bootstrap.session_id.clone();
        let mut plan = PlanPane::new();
        if let Some(saved_plan) = bootstrap.plan.clone() {
            plan.set_plan(saved_plan);
            plan.review = false;
            plan.running = false;
            plan.pending = false;
        }
        let custom_commands =
            crate::commands::CommandRegistry::load(&ctx.cwd, config.project_trusted);
        let skills = crate::skills::SkillRegistry::load(&ctx.cwd, config.project_trusted);
        let mention_files = mention_index(&ctx.cwd);
        let mut app = Self {
            theme,
            syntax: SyntaxEngine::new(),
            focus: Focus::Chat,
            main_view: MainView::Chat,
            session_cursor: session_meta
                .iter()
                .position(|meta| meta.id == current_session)
                .unwrap_or(0),
            hovered_session: None,
            marquee_tick: 0,
            chat_insert: true,
            chat: bootstrap.chat,
            tools: bootstrap.tools,
            plan,
            diff: DiffPane::new(),
            agents: AgentPane::new(),
            input: TextInput::new(),
            prompt_history: Vec::new(),
            history_cursor: None,
            pastes: Vec::new(),
            paste_counter: 0,
            mention_files,
            overlay: None,
            approval: None,
            question: None,
            toast: None,
            ctx,
            config,
            config_path,
            custom_commands,
            skills,
            store,
            agent_tx,
            ui_rx,
            provider,
            model,
            mode,
            effort,
            tokens_in: 0,
            tokens_out: 0,
            cache_read: 0,
            cache_write: 0,
            status_line: None,
            interrupt: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            current_session,
            session_meta,
            session_states: HashMap::new(),
            layout: LayoutAreas::default(),
            turn_started: None,
            last_draw: Instant::now(),
            busy: false,
            should_quit: false,
            dirty: true,
            spinner: 0,
            status_text: "ready".to_string(),
            show_sidebar: true,
            show_rail: true,
        };
        app.chat.push_info(format!(
            "palicode {} · {} / {} · mode {}",
            env!("CARGO_PKG_VERSION"),
            app.provider,
            app.model,
            app.mode
        ));
        let stored_todos = app
            .store
            .as_ref()
            .and_then(|store| store.load_todos(&app.current_session).ok())
            .unwrap_or_default();
        if !stored_todos.is_empty()
            && let Ok(mut todos) = app.ctx.todos.lock()
        {
            *todos = stored_todos;
        }
        app.chat
            .push_info("Esc: normal · i/Enter: type · Ctrl+K: palette · Tab: panes · /plan <task>");
        if !app.config_path.is_file() {
            app.chat.push_info(format!(
                "No config at {} — using defaults. Run `palicode config --init` to create one.",
                app.config_path.display()
            ));
        }
        if let Some(recovered) = bootstrap.recovered {
            app.chat.push_info(format!(
                "Recovered interrupted session: {recovered} (press s to switch)"
            ));
        }
        app
    }

    pub async fn run(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
        self.send(AgentCommand::RefreshStatusLine);
        let mut events = EventStream::new();
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        loop {
            if self.dirty && (!self.busy || self.last_draw.elapsed() >= Duration::from_millis(33)) {
                terminal.draw(|frame| self.draw(frame))?;
                self.last_draw = Instant::now();
                self.dirty = false;
            }

            tokio::select! {
                message = self.ui_rx.recv() => {
                    match message {
                        Some(message) => {
                            self.on_ui_message(message);
                            while let Ok(message) = self.ui_rx.try_recv() {
                                self.on_ui_message(message);
                            }
                        }
                        None => {
                            self.chat.push_error("agent worker stopped");
                            self.should_quit = true;
                        }
                    }
                    self.dirty = true;
                }
                event = events.next() => {
                    if let Some(Ok(event)) = event {
                        self.on_terminal_event(event);
                        self.dirty = true;
                    }
                }
                _ = ticker.tick() => {
                    self.on_tick();
                }
            }

            if self.should_quit {
                break;
            }
        }
        Ok(())
    }

    fn on_tick(&mut self) {
        self.spinner = self.spinner.wrapping_add(1);
        self.marquee_tick = self.marquee_tick.wrapping_add(1);
        if let Some(toast) = &self.toast
            && toast.expires <= Instant::now()
        {
            self.toast = None;
            self.dirty = true;
        }
        let agents_running = self
            .agents
            .entries
            .iter()
            .any(|entry| entry.state == SubagentState::Started);
        if self.busy
            || agents_running
            || self.toast.is_some()
            || self.hovered_session.is_some()
            || self.focus == Focus::Sessions
        {
            self.dirty = true;
        }
    }

    fn on_terminal_event(&mut self, event: CrosstermEvent) {
        match event {
            CrosstermEvent::Key(key) if key.kind != KeyEventKind::Release => {
                self.handle_key(key);
            }
            CrosstermEvent::Paste(text) => {
                self.handle_paste(&text);
                self.dirty = true;
            }
            CrosstermEvent::Mouse(mouse) => {
                self.handle_mouse(mouse);
                self.dirty = true;
            }
            CrosstermEvent::Resize(_, _) => {
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.approval.is_some() || self.overlay.is_some() {
            if self.hovered_session.take().is_some() {
                self.dirty = true;
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.handle_mouse_scroll(mouse.column, mouse.row, true),
            MouseEventKind::ScrollDown => self.handle_mouse_scroll(mouse.column, mouse.row, false),
            MouseEventKind::Moved => {
                let hovered = self.session_index_at(mouse.column, mouse.row);
                if hovered != self.hovered_session {
                    self.hovered_session = hovered;
                    self.marquee_tick = 0;
                    self.dirty = true;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_mouse_click(mouse.column, mouse.row)
            }
            _ => {}
        }
    }

    fn session_index_at(&self, x: u16, y: u16) -> Option<usize> {
        if !rect_contains(self.layout.sessions, x, y) {
            return None;
        }
        let list_top = self.layout.sessions.y.saturating_add(4);
        let list_height = self.layout.sessions.height.saturating_sub(5) as usize;
        if list_height == 0 || y < list_top || y >= list_top + list_height as u16 {
            return None;
        }
        let selected = if self.focus == Focus::Sessions {
            self.session_cursor
        } else {
            self.session_meta
                .iter()
                .position(|meta| meta.id == self.current_session)
                .unwrap_or(0)
        };
        let offset = selected.saturating_sub(list_height.saturating_sub(1));
        let index = offset + (y - list_top) as usize;
        (index < self.session_meta.len()).then_some(index)
    }

    fn handle_mouse_scroll(&mut self, x: u16, y: u16, up: bool) {
        let delta = if up { -1isize } else { 1 };
        if self.overlay.is_some() {
            match &mut self.overlay {
                Some(Overlay::Tools(state)) => {
                    let len = self.tools.len();
                    if len > 0 {
                        state.selected =
                            (state.selected as isize + delta).clamp(0, len as isize - 1) as usize;
                    }
                }
                Some(Overlay::Models(picker)) => {
                    let len = filtered_models(picker).len();
                    if len > 0 {
                        picker.selected =
                            (picker.selected as isize + delta).clamp(0, len as isize - 1) as usize;
                    }
                }
                _ => {}
            }
            return;
        }

        if rect_contains(self.layout.sessions, x, y) {
            if !self.session_meta.is_empty() {
                self.session_cursor = (self.session_cursor as isize + delta)
                    .clamp(0, self.session_meta.len() as isize - 1)
                    as usize;
            }
        } else if rect_contains(self.layout.chat, x, y) {
            if self.main_view == MainView::Diff {
                self.diff.next_hunk(delta);
            } else {
                self.chat.scroll_by(delta * 3);
            }
        } else if rect_contains(self.layout.plan, x, y) {
            self.plan.move_cursor(delta);
        } else if rect_contains(self.layout.agents, x, y) {
            self.agents.move_cursor(delta);
        }
    }

    fn handle_mouse_click(&mut self, x: u16, y: u16) {
        if self.overlay.is_some() {
            return;
        }
        if rect_contains(self.layout.new_session, x, y) {
            self.new_session();
        } else if rect_contains(self.layout.sessions, x, y) {
            self.focus_pane(Focus::Sessions, false);
            if let Some(index) = self.session_index_at(x, y) {
                self.session_cursor = index;
            }
        } else if rect_contains(self.layout.input, x, y) {
            self.focus_pane(Focus::Chat, true);
        } else if rect_contains(self.layout.chat, x, y) {
            if self.main_view == MainView::Diff {
                self.focus_pane(Focus::Diff, false);
                if y > self.layout.chat.y {
                    self.diff.select_row(y - self.layout.chat.y - 1);
                }
            } else {
                self.focus_pane(Focus::Chat, false);
            }
        } else if rect_contains(self.layout.plan, x, y) {
            self.focus_pane(Focus::Plan, false);
            if y > self.layout.plan.y {
                self.plan.select_row(y - self.layout.plan.y - 1);
            }
        } else if rect_contains(self.layout.agents, x, y) {
            self.focus_pane(Focus::Agents, false);
        } else if rect_contains(self.layout.status, x, y) {
            // Status bar is informational.
        }
    }

    fn handle_paste(&mut self, text: &str) {
        if self.approval.is_some() || self.question.is_some() {
            return;
        }
        let chat_paste: String = text
            .chars()
            .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
            .filter(|ch| !ch.is_control())
            .collect();
        let secret_paste: String = text
            .chars()
            .filter(|ch| !ch.is_control() && !ch.is_whitespace())
            .collect();

        match &mut self.overlay {
            Some(Overlay::Settings(state)) => {
                for ch in secret_paste.chars() {
                    state.input.insert(ch);
                }
            }
            Some(Overlay::Palette(state)) => {
                for ch in chat_paste.chars() {
                    state.input.insert(ch);
                }
                state.selected = 0;
            }
            Some(Overlay::Models(picker)) => {
                for ch in chat_paste.chars() {
                    picker.input.insert(ch);
                }
                picker.selected = 0;
            }
            Some(Overlay::PlanEdit(state)) => {
                for ch in chat_paste.chars() {
                    state.input.insert(ch);
                }
            }
            Some(Overlay::Help)
            | Some(Overlay::Tools(_))
            | Some(Overlay::Tasks(_))
            | Some(Overlay::Permissions { .. })
            | Some(Overlay::Mentions(_))
            | Some(Overlay::Commands(_)) => {}
            None => {
                if self.focus == Focus::Chat && self.chat_insert {
                    if text.contains('\n') || text.len() > 500 {
                        self.pastes.push(text.to_string());
                        self.paste_counter += 1;
                        let lines = text.lines().count().max(1);
                        let marker = format!("[paste #{}: {} lines]", self.paste_counter, lines);
                        for ch in marker.chars() {
                            self.input.insert(ch);
                        }
                    } else {
                        for ch in chat_paste.chars() {
                            self.input.insert(ch);
                        }
                    }
                }
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        if self.approval.is_some() {
            self.handle_approval_key(key);
            return;
        }

        if self.question.is_some() {
            self.handle_question_key(key);
            return;
        }

        if key.code == KeyCode::F(1) {
            self.close_overlay();
            self.overlay = Some(Overlay::Help);
            return;
        }

        if key.code == KeyCode::F(2) {
            if matches!(self.overlay, Some(Overlay::Settings(_))) {
                self.close_overlay();
            } else {
                self.close_overlay();
                self.open_settings();
            }
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('b') {
            self.show_sidebar = !self.show_sidebar;
            self.notify(
                if self.show_sidebar {
                    "Sidebar shown"
                } else {
                    "Sidebar hidden"
                },
                self.theme.palette.accent,
            );
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('e') {
            self.show_rail = !self.show_rail;
            self.notify(
                if self.show_rail {
                    "Plan/agents rail shown"
                } else {
                    "Plan/agents rail hidden"
                },
                self.theme.palette.accent,
            );
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('k') {
            if matches!(self.overlay, Some(Overlay::Palette(_))) {
                self.overlay = None;
            } else {
                self.close_overlay();
                self.open_palette();
            }
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char(',') {
            if matches!(self.overlay, Some(Overlay::Settings(_))) {
                self.close_overlay();
            } else {
                self.close_overlay();
                self.open_settings();
            }
            return;
        }

        if self.overlay.is_some() {
            self.handle_overlay_key(key);
            return;
        }

        if key.code == KeyCode::Esc && self.busy {
            self.interrupt
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.status_text = "interrupting".to_string();
            self.notify("Interrupting…", self.theme.palette.warning);
            return;
        }

        if key.code == KeyCode::Tab {
            let mut next = self.focus.next();
            if next == Focus::Plan && !self.plan_visible() {
                next = next.next();
            }
            self.focus_pane(next, false);
            return;
        }
        if key.code == KeyCode::BackTab {
            let mut previous = self.focus.previous();
            if previous == Focus::Plan && !self.plan_visible() {
                previous = previous.previous();
            }
            self.focus_pane(previous, false);
            return;
        }

        if self.focus == Focus::Chat && self.chat_insert {
            self.handle_chat_insert(key);
            return;
        }

        self.handle_normal_key(key);
    }

    fn handle_chat_insert(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
            self.cycle_history();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && (key.code == KeyCode::Char('j') || key.code == KeyCode::Enter)
        {
            self.input.insert_newline();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('v') {
            self.paste_image();
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if self.busy {
                    self.interrupt
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.status_text = "interrupting".to_string();
                    self.notify("Interrupting…", self.theme.palette.warning);
                } else {
                    self.chat_insert = false;
                }
            }
            KeyCode::Enter => self.submit_input(),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Up => self.chat.scroll_by(-3),
            KeyCode::Down => self.chat.scroll_by(3),
            KeyCode::PageUp => self.chat.scroll_by(-12),
            KeyCode::PageDown => self.chat.scroll_by(12),
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.input.insert(ch);
                if ch == '@' {
                    self.open_mentions();
                } else if ch == '/' {
                    self.open_commands();
                }
            }
            _ => {}
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let bindings = self.config.keybindings.clone();
        if crate::config::KeybindingsConfig::matches(&bindings.quit, key.code, control) {
            if self.focus == Focus::Chat {
                self.should_quit = true;
            } else {
                self.focus_pane(Focus::Chat, false);
            }
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.help, key.code, control) {
            self.overlay = Some(Overlay::Help);
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.new_session, key.code, control)
            && self.focus != Focus::Plan
        {
            self.new_session();
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.toggle_diff, key.code, control)
            && self.focus != Focus::Plan
            && self.focus != Focus::Sessions
            && self.focus != Focus::Diff
        {
            self.focus_pane(Focus::Diff, false);
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.focus_chat, key.code, control) {
            self.focus_pane(Focus::Chat, false);
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.focus_sessions, key.code, control) {
            self.focus_sessions();
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.focus_plan, key.code, control)
            && self.plan_visible()
        {
            self.focus_pane(Focus::Plan, false);
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.focus_agents, key.code, control)
            && self.focus == Focus::Chat
        {
            self.focus_pane(Focus::Agents, false);
            return;
        }
        if control {
            return;
        }
        match key.code {
            KeyCode::Char('?') => {
                self.overlay = Some(Overlay::Help);
                return;
            }
            KeyCode::Char('m') => {
                self.open_models();
                return;
            }
            KeyCode::Char('p') => {
                if self.plan_visible() {
                    self.focus_pane(Focus::Plan, false);
                } else {
                    self.notify("No plan yet — use /plan <task>", self.theme.palette.warning);
                }
                return;
            }
            KeyCode::Char('d') if self.focus != Focus::Plan && self.focus != Focus::Sessions => {
                self.focus_pane(Focus::Diff, false);
                return;
            }
            KeyCode::Char('t') => {
                self.open_tools();
                return;
            }
            KeyCode::Char('c') => {
                self.focus_pane(Focus::Chat, false);
                return;
            }
            KeyCode::Char('s') => {
                self.focus_sessions();
                return;
            }
            KeyCode::Char('T') => {
                self.open_tasks();
                return;
            }
            KeyCode::Char('n') if self.focus != Focus::Plan => {
                self.new_session();
                return;
            }
            KeyCode::Esc => {
                if self.focus == Focus::Chat {
                    self.input.clear();
                } else {
                    self.focus_pane(Focus::Chat, false);
                }
                return;
            }
            KeyCode::Char('q') => {
                if self.focus == Focus::Chat {
                    self.should_quit = true;
                } else {
                    self.focus_pane(Focus::Chat, false);
                }
                return;
            }
            _ => {}
        }

        match self.focus {
            Focus::Sessions => self.handle_sessions_key(key),
            Focus::Chat => self.handle_chat_normal(key),
            Focus::Plan => self.handle_plan_key(key),
            Focus::Diff => self.handle_diff_key(key),
            Focus::Agents => self.handle_agents_key(key),
        }
    }

    fn handle_chat_normal(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('i') | KeyCode::Enter => {
                self.main_view = MainView::Chat;
                self.chat_insert = true;
            }
            KeyCode::Char('/') => {
                self.main_view = MainView::Chat;
                self.chat_insert = true;
                self.input.insert('/');
            }
            KeyCode::Char('j') | KeyCode::Down => self.chat.scroll_by(3),
            KeyCode::Char('k') | KeyCode::Up => self.chat.scroll_by(-3),
            KeyCode::PageDown => self.chat.scroll_by(12),
            KeyCode::PageUp => self.chat.scroll_by(-12),
            KeyCode::Char('g') | KeyCode::Home => self.chat.scroll_to_top(),
            KeyCode::Char('G') | KeyCode::End => self.chat.scroll_to_bottom(),
            KeyCode::Char('z') => {
                self.chat.toggle_thinking();
                self.notify(
                    if self.chat.thinking_expanded {
                        "Thinking expanded"
                    } else {
                        "Thinking collapsed"
                    },
                    self.theme.palette.accent,
                );
            }
            _ => {}
        }
    }

    fn handle_plan_key(&mut self, key: KeyEvent) {
        if self.plan.reorder {
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    if self.plan.move_step(1) {
                        self.persist_plan();
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if self.plan.move_step(-1) {
                        self.persist_plan();
                    }
                }
                KeyCode::Enter | KeyCode::Esc | KeyCode::Char('r') => {
                    self.plan.toggle_reorder();
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.plan.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.plan.move_cursor(-1),
            KeyCode::Char(' ') => self.plan.toggle_selected(),
            KeyCode::Char('a') => self.plan.select_all(),
            KeyCode::Char('n') => self.plan.select_none(),
            KeyCode::Char('r') => self.plan.toggle_reorder(),
            KeyCode::Char('d') => {
                if self.plan.delete_selected() {
                    self.persist_plan();
                    self.notify("Removed plan step", self.theme.palette.dim);
                } else {
                    self.notify("Cannot delete the last step", self.theme.palette.warning);
                }
            }
            KeyCode::Char('e') => self.edit_plan_step(),
            KeyCode::Enter => self.execute_plan(),
            _ => {}
        }
    }

    fn handle_diff_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.diff.next_hunk(1),
            KeyCode::Char('k') | KeyCode::Up => self.diff.next_hunk(-1),
            KeyCode::Char('l') => self.diff.next_file(1),
            KeyCode::Char('h') => self.diff.next_file(-1),
            KeyCode::Left => self.diff.scroll_horizontal(-4),
            KeyCode::Right => self.diff.scroll_horizontal(4),
            KeyCode::Char('u') => self.diff.toggle_mode(),
            KeyCode::Char('a') => {
                if let Some(message) = self.diff.accept_hunk() {
                    self.notify(message, self.theme.palette.success);
                }
            }
            KeyCode::Char('A') => {
                if let Some(message) = self.diff.accept_file() {
                    self.notify(message, self.theme.palette.success);
                }
            }
            KeyCode::Char('r') => match self.diff.reject_hunk(&self.ctx) {
                Ok(message) => self.notify(message, self.theme.palette.warning),
                Err(err) => self.error(format!("{err:#}")),
            },
            KeyCode::Char('R') => match self.diff.reject_file(&self.ctx) {
                Ok(message) => self.notify(message, self.theme.palette.warning),
                Err(err) => self.error(format!("{err:#}")),
            },
            _ => {}
        }
    }

    fn handle_agents_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.agents.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.agents.move_cursor(-1),
            KeyCode::Enter | KeyCode::Char(' ') => self.agents.toggle_expanded(),
            _ => {}
        }
    }

    fn handle_sessions_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                if !self.session_meta.is_empty() {
                    self.session_cursor =
                        (self.session_cursor + 1).min(self.session_meta.len() - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.session_cursor = self.session_cursor.saturating_sub(1);
            }
            KeyCode::Enter => {
                if let Some(meta) = self.session_meta.get(self.session_cursor) {
                    let id = meta.id.clone();
                    self.switch_session(id);
                }
            }
            KeyCode::Char('n') => self.new_session(),
            KeyCode::Char('d') => {
                if let Some(meta) = self.session_meta.get(self.session_cursor) {
                    let id = meta.id.clone();
                    self.delete_session(id);
                }
            }
            _ => {}
        }
    }

    fn handle_approval_key(&mut self, key: KeyEvent) {
        let response = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => Some(ApprovalResponse::Allow),
            KeyCode::Char('a') | KeyCode::Char('A') => Some(ApprovalResponse::AllowAlways),
            KeyCode::Char('p') | KeyCode::Char('P') => Some(ApprovalResponse::AllowProject),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                Some(ApprovalResponse::Deny {
                    reason: "denied by user".to_string(),
                })
            }
            KeyCode::Up => {
                if let Some(approval) = &mut self.approval {
                    approval.scroll = approval.scroll.saturating_sub(2);
                }
                None
            }
            KeyCode::Down => {
                if let Some(approval) = &mut self.approval {
                    approval.scroll = approval.scroll.saturating_add(2);
                }
                None
            }
            _ => None,
        };

        if let Some(response) = response {
            let Some(modal) = self.approval.take() else {
                return;
            };
            let tool = modal.request.tool.clone();
            let _ = modal.reply.send(response.clone());
            let message = match response {
                ApprovalResponse::Allow => format!("Allowed {tool}"),
                ApprovalResponse::AllowAlways => format!("Allowed {tool} for this session"),
                ApprovalResponse::AllowProject => format!("Allowed {tool} in project config"),
                ApprovalResponse::Deny { .. } => format!("Denied {tool}"),
            };
            let color = match response {
                ApprovalResponse::Deny { .. } => self.theme.palette.error,
                _ => self.theme.palette.success,
            };
            self.notify(message, color);
        }
    }

    /// Keys for the agent `ask_user` modal: pick a choice with up/down or a
    /// number key, type free text for a custom answer, Enter submits, Esc
    /// skips so the agent proceeds on its own.
    fn handle_question_key(&mut self, key: KeyEvent) {
        enum Answer {
            Choice(String),
            Text(String),
            Skipped,
        }
        let mut submitted: Option<Answer> = None;
        if let Some(modal) = &mut self.question {
            if !modal.request.choices.is_empty() {
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        modal.selected = modal.selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        modal.selected = (modal.selected + 1).min(modal.request.choices.len() - 1);
                    }
                    KeyCode::Char(digit @ '1'..='8') => {
                        let index = digit as usize - '1' as usize;
                        if let Some(choice) = modal.request.choices.get(index) {
                            submitted = Some(Answer::Choice(choice.clone()));
                        }
                    }
                    _ => {}
                }
            }
            if submitted.is_none() {
                match key.code {
                    KeyCode::Enter => {
                        let text = modal.input.take().trim().to_string();
                        let has_choices = !modal.request.choices.is_empty();
                        if !text.is_empty() && modal.request.allow_free_text {
                            submitted = Some(Answer::Text(text));
                        } else if has_choices && text.is_empty() {
                            submitted = modal
                                .request
                                .choices
                                .get(modal.selected)
                                .map(|choice| Answer::Choice(choice.clone()));
                        }
                    }
                    KeyCode::Esc => {
                        submitted = Some(Answer::Skipped);
                    }
                    KeyCode::Backspace => {
                        modal.input.backspace();
                    }
                    KeyCode::Char(ch)
                        if !key
                            .modifiers
                            .contains(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        modal.input.insert(ch);
                    }
                    _ => {}
                }
            }
        }
        if let Some(answer) = submitted
            && let Some(modal) = self.question.take()
        {
            let response = match answer {
                Answer::Choice(choice) => QuestionAnswer::Choice(choice),
                Answer::Text(text) => QuestionAnswer::Text(text),
                Answer::Skipped => QuestionAnswer::Skipped,
            };
            let _ = modal.reply.send(response);
            self.status_text = "answer sent".to_string();
            self.dirty = true;
        }
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            self.close_overlay();
            return;
        }

        let Some(mut overlay) = self.overlay.take() else {
            return;
        };
        let mut close = false;
        let mut action = None;
        let mut model_selection: Option<ModelChoice> = None;
        let mut mention_accept: Option<MentionState> = None;
        let mut command_accept: Option<CommandState> = None;
        let mut command_space = false;

        match &mut overlay {
            Overlay::Help => {
                if matches!(key.code, KeyCode::Char('?') | KeyCode::Char('q')) {
                    close = true;
                }
            }
            Overlay::Mentions(state) => match key.code {
                KeyCode::Esc => close = true,
                KeyCode::Enter | KeyCode::Tab => {
                    action = None;
                    mention_accept = Some(MentionState {
                        query: state.query.clone(),
                        start: state.start,
                        matches: state.matches.clone(),
                        selected: state.selected,
                    });
                    close = true;
                }
                KeyCode::Up => {
                    state.selected = state.selected.saturating_sub(1);
                }
                KeyCode::Down => {
                    if !state.matches.is_empty() {
                        state.selected = (state.selected + 1).min(state.matches.len() - 1);
                    }
                }
                KeyCode::Backspace => {
                    state.query.pop();
                    state.matches = filter_mentions(&self.mention_files, &state.query);
                    state.selected = 0;
                    if state.query.is_empty() {
                        close = true;
                    }
                }
                KeyCode::Char(ch) => {
                    state.query.push(ch);
                    state.matches = filter_mentions(&self.mention_files, &state.query);
                    state.selected = 0;
                }
                _ => {}
            },
            Overlay::Commands(state) => match key.code {
                KeyCode::Esc => close = true,
                KeyCode::Enter | KeyCode::Tab => {
                    command_accept = Some(CommandState {
                        query: state.query.clone(),
                        start: state.start,
                        entries: state.entries.clone(),
                        selected: state.selected,
                    });
                    close = true;
                }
                KeyCode::Up => {
                    state.selected = state.selected.saturating_sub(1);
                }
                KeyCode::Down => {
                    if !state.entries.is_empty() {
                        state.selected = (state.selected + 1).min(state.entries.len() - 1);
                    }
                }
                KeyCode::Backspace => {
                    state.query.pop();
                    state.entries = self.filtered_commands(&state.query);
                    state.selected = 0;
                    if state.query.is_empty() {
                        close = true;
                    }
                }
                KeyCode::Char(' ') => {
                    command_accept = Some(CommandState {
                        query: state.query.clone(),
                        start: state.start,
                        entries: state.entries.clone(),
                        selected: state.selected,
                    });
                    command_space = true;
                    close = true;
                }
                KeyCode::Char(ch) => {
                    state.query.push(ch);
                    state.entries = self.filtered_commands(&state.query);
                    state.selected = 0;
                }
                _ => {}
            },
            Overlay::Permissions { scroll, .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => close = true,
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                _ => {}
            },
            Overlay::Palette(state) => {
                let query = state.input.value();
                let actions = self.filtered_actions(&query);
                match key.code {
                    KeyCode::Enter => {
                        action = actions.get(state.selected).cloned();
                        close = true;
                    }
                    KeyCode::Up => {
                        state.selected = state.selected.saturating_sub(1);
                    }
                    KeyCode::Down => {
                        if !actions.is_empty() {
                            state.selected = (state.selected + 1).min(actions.len() - 1);
                        }
                    }
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        state.input.insert(ch);
                        state.selected = 0;
                    }
                    KeyCode::Backspace => {
                        state.input.backspace();
                        state.selected = 0;
                    }
                    KeyCode::Delete => state.input.delete(),
                    KeyCode::Left => state.input.left(),
                    KeyCode::Right => state.input.right(),
                    KeyCode::Home => state.input.home(),
                    KeyCode::End => state.input.end(),
                    _ => {}
                }
            }
            Overlay::Models(picker) => {
                let models = filtered_models(picker);
                match key.code {
                    KeyCode::Enter => {
                        model_selection = models.get(picker.selected).cloned();
                        close = true;
                    }
                    KeyCode::Up => picker.selected = picker.selected.saturating_sub(1),
                    KeyCode::Down => {
                        if !models.is_empty() {
                            picker.selected = (picker.selected + 1).min(models.len() - 1);
                        }
                    }
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        picker.input.insert(ch);
                        picker.selected = 0;
                    }
                    KeyCode::Backspace => {
                        picker.input.backspace();
                        picker.selected = 0;
                    }
                    KeyCode::Delete => picker.input.delete(),
                    KeyCode::Left => picker.input.left(),
                    KeyCode::Right => picker.input.right(),
                    KeyCode::Home => picker.input.home(),
                    KeyCode::End => picker.input.end(),
                    _ => {}
                }
            }
            Overlay::Tools(state) => {
                let len = self.tools.len();
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        if len > 0 {
                            state.selected = (state.selected + 1).min(len - 1);
                        }
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        state.selected = state.selected.saturating_sub(1);
                    }
                    KeyCode::Char('g') => state.selected = 0,
                    KeyCode::Char('G') => state.selected = len.saturating_sub(1),
                    KeyCode::Enter => {
                        let selected = state.selected;
                        if let Some(tool) = self.tools.get_mut(selected) {
                            tool.expanded = !tool.expanded;
                            self.chat.invalidate_transcript();
                        }
                    }
                    _ => {}
                }
            }
            Overlay::PlanEdit(state) => match key.code {
                KeyCode::Enter => {
                    let index = state.index;
                    let value = state.input.value();
                    if self.plan.edit_description(index, value) {
                        self.persist_plan();
                        self.notify("Step updated", self.theme.palette.success);
                    } else {
                        self.notify("Description cannot be empty", self.theme.palette.warning);
                    }
                    close = true;
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    state.input.insert(ch);
                }
                KeyCode::Backspace => state.input.backspace(),
                KeyCode::Delete => state.input.delete(),
                KeyCode::Left => state.input.left(),
                KeyCode::Right => state.input.right(),
                KeyCode::Home => state.input.home(),
                KeyCode::End => state.input.end(),
                _ => {}
            },
            Overlay::Tasks(state) => {
                let len = state.tasks.len();
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        if len > 0 {
                            state.selected = (state.selected + 1).min(len - 1);
                        }
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        state.selected = state.selected.saturating_sub(1);
                    }
                    KeyCode::Enter => {
                        if let Some(task) = state.tasks.get(state.selected) {
                            self.plan.cursor = task.index;
                            self.focus_pane(Focus::Plan, false);
                            close = true;
                            self.status_text = format!("task: {}", task.title);
                        }
                    }
                    _ => {}
                }
            }
            Overlay::Settings(state) => match key.code {
                KeyCode::Enter => {
                    let key_value = state.input.value().trim().to_string();
                    if key_value.is_empty() {
                        state.status = Some((
                            "Paste or type an API key first".to_string(),
                            self.theme.palette.warning,
                        ));
                    } else {
                        match credentials::set_key(credentials::OPENCODE_PROVIDER, &key_value) {
                            Ok(path) => {
                                state.input.wipe();
                                close = true;
                                self.chat.push_info(format!(
                                    "OpenCode API key saved to {} (mode 0600). Use palette → Switch provider: opencode.",
                                    path.display()
                                ));
                                self.notify(
                                    "OpenCode API key saved securely",
                                    self.theme.palette.success,
                                );
                            }
                            Err(err) => {
                                state.status = Some((format!("{err:#}"), self.theme.palette.error));
                            }
                        }
                    }
                }
                KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    match credentials::remove_key(credentials::OPENCODE_PROVIDER) {
                        Ok(_) => {
                            state.input.wipe();
                            state.status = Some((
                                "Stored OpenCode key removed".to_string(),
                                self.theme.palette.warning,
                            ));
                        }
                        Err(err) => {
                            state.status = Some((format!("{err:#}"), self.theme.palette.error));
                        }
                    }
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    state.input.insert(ch);
                }
                KeyCode::Backspace => state.input.backspace(),
                KeyCode::Delete => state.input.delete(),
                KeyCode::Left => state.input.left(),
                KeyCode::Right => state.input.right(),
                KeyCode::Home => state.input.home(),
                KeyCode::End => state.input.end(),
                _ => {}
            },
        }

        if !close {
            self.overlay = Some(overlay);
        }
        if let Some(state) = mention_accept {
            self.accept_mention(state);
        }
        if let Some(state) = command_accept {
            self.accept_command(state);
            if command_space && !self.input.value().ends_with(' ') {
                self.input.insert(' ');
            }
        }
        if let Some(action) = action {
            self.perform_action(action);
        }
        if let Some(choice) = model_selection {
            if choice.provider == self.provider {
                self.send(AgentCommand::SetModel(choice.model.clone()));
                self.notify(
                    format!("Switching model to {}…", choice.model),
                    self.theme.palette.accent,
                );
            } else {
                self.send(AgentCommand::SetProviderModel {
                    provider: choice.provider.clone(),
                    model: choice.model.clone(),
                });
                self.notify(
                    format!("Switching to {}/{}…", choice.provider, choice.model),
                    self.theme.palette.accent,
                );
            }
        }
    }

    fn open_mentions(&mut self) {
        let value = self.input.value();
        let Some(start) = value.rfind('@') else {
            return;
        };
        if start > 0 {
            let previous = value[..start].chars().next_back();
            if !previous.is_some_and(|ch| ch.is_whitespace()) {
                return;
            }
        }
        let query = value[start + 1..].to_string();
        let matches = filter_mentions(&self.mention_files, &query);
        self.overlay = Some(Overlay::Mentions(MentionState {
            query,
            start,
            matches,
            selected: 0,
        }));
    }

    fn accept_mention(&mut self, state: MentionState) {
        if let Some(path) = state.matches.get(state.selected) {
            self.input.replace_from(state.start, &format!("@{path} "));
        }
        self.overlay = None;
    }

    fn open_commands(&mut self) {
        let value = self.input.value();
        let Some(start) = value.rfind('/') else {
            return;
        };
        if start > 0 {
            let previous = value[..start].chars().next_back();
            if !previous.is_some_and(|ch| ch.is_whitespace()) {
                return;
            }
        }
        let query = value[start + 1..].to_string();
        let entries = self.filtered_commands(&query);
        self.overlay = Some(Overlay::Commands(CommandState {
            query,
            start,
            entries,
            selected: 0,
        }));
    }

    fn filtered_commands(&self, query: &str) -> Vec<CommandEntry> {
        let query = query.to_ascii_lowercase();
        let mut entries = Vec::new();
        for (name, description, takes_args) in builtin_slash_commands() {
            if !query.is_empty() && !name.contains(&query) {
                continue;
            }
            entries.push(CommandEntry {
                insert: format!("/{name}{}", if takes_args { " " } else { "" }),
                description: description.to_string(),
            });
        }
        for command in self.custom_commands.list() {
            if !query.is_empty() && !command.name.to_ascii_lowercase().contains(&query) {
                continue;
            }
            entries.push(CommandEntry {
                insert: format!("/{} ", command.name),
                description: command.description.clone(),
            });
        }
        for skill in self.skills.list() {
            if !query.is_empty() && !skill.name.to_ascii_lowercase().contains(&query) {
                continue;
            }
            entries.push(CommandEntry {
                insert: format!("/{} ", skill.name),
                description: format!("skill · {}", skill.description),
            });
        }
        entries.sort_by(|left, right| left.insert.cmp(&right.insert));
        entries
    }

    fn accept_command(&mut self, state: CommandState) {
        if let Some(entry) = state.entries.get(state.selected) {
            self.input.replace_from(state.start, &entry.insert);
        }
        self.overlay = None;
    }

    fn cycle_history(&mut self) {
        if self.prompt_history.is_empty() {
            return;
        }
        let index = match self.history_cursor {
            None => self.prompt_history.len() - 1,
            Some(index) if index > 0 => index - 1,
            Some(_) => {
                self.history_cursor = None;
                self.input.clear();
                return;
            }
        };
        self.history_cursor = Some(index);
        self.input.set(self.prompt_history[index].clone());
    }

    fn expand_pastes(&self, text: String) -> String {
        let mut text = text;
        for (index, paste) in self.pastes.iter().enumerate() {
            let marker = format!("[paste #{}:", index + 1);
            if let Some(start) = text.find(&marker) {
                let Some(end) = text[start..].find(']').map(|end| start + end + 1) else {
                    continue;
                };
                text.replace_range(start..end, paste);
            }
        }
        text
    }

    fn paste_image(&mut self) {
        let candidates: Vec<(&str, Vec<&str>)> = vec![
            ("wl-paste", vec!["--no-newline", "--type", "image/png"]),
            (
                "xclip",
                vec!["-selection", "clipboard", "-t", "image/png", "-o"],
            ),
            ("xsel", vec!["--clipboard", "--output"]),
        ];
        let mut data = None;
        for (program, args) in candidates {
            let output = std::process::Command::new(program)
                .args(args)
                .stdin(std::process::Stdio::null())
                .output();
            if let Ok(output) = output
                && output.status.success()
                && !output.stdout.is_empty()
            {
                data = Some(output.stdout);
                break;
            }
        }
        let Some(data) = data else {
            self.notify(
                "No image on the clipboard (wl-paste/xclip unavailable or empty)",
                self.theme.palette.warning,
            );
            return;
        };
        let dir = self.ctx.cwd.join(".palicode").join("inbox");
        if std::fs::create_dir_all(&dir).is_err() {
            self.notify("Cannot create .palicode/inbox", self.theme.palette.error);
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let relative = format!(".palicode/inbox/paste-{stamp}.png");
        let path = self.ctx.cwd.join(&relative);
        if std::fs::write(&path, data).is_err() {
            self.notify("Cannot save pasted image", self.theme.palette.error);
            return;
        }
        self.input.insert('@');
        for ch in relative.chars() {
            self.input.insert(ch);
        }
        self.notify(
            format!("Image saved to {relative} (use read_media)"),
            self.theme.palette.success,
        );
    }

    fn submit_input(&mut self) {
        let value = self.input.take();
        let value = self.expand_pastes(value);
        let value = value.trim().to_string();
        if value.is_empty() {
            return;
        }
        if self.busy {
            self.input.set(value);
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }

        if let Some(command) = value.strip_prefix('!') {
            if command.trim().is_empty() {
                self.notify("Usage: !command", self.theme.palette.warning);
                return;
            }
            self.record_prompt(&value);
            self.chat.push_user(value.clone());
            self.chat_insert = false;
            self.busy = true;
            self.turn_started = Some(Instant::now());
            self.status_text = "running shell".to_string();
            self.send(AgentCommand::LocalShell(command.trim().to_string()));
            return;
        }
        if value == "/help" || value == "/?" {
            self.overlay = Some(Overlay::Help);
            return;
        }
        if value == "/clear" {
            self.clear_chat();
            return;
        }
        if value == "/quit" || value == "/q" {
            self.should_quit = true;
            return;
        }
        if value == "/model" {
            self.open_models();
            return;
        }
        if value.trim_end() == "/rewind" {
            self.chat.push_user("/rewind");
            self.status_text = "rewinding".to_string();
            self.send(AgentCommand::Rewind);
            return;
        }
        if value == "/undo" || value.starts_with("/undo ") {
            let count = value
                .strip_prefix("/undo")
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .and_then(|text| text.parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, 10);
            self.chat.push_user(format!("/undo {count}"));
            self.status_text = "undoing".to_string();
            self.send(AgentCommand::Undo(count));
            return;
        }
        if value == "/redo" {
            self.chat.push_user("/redo");
            self.status_text = "redoing".to_string();
            self.send(AgentCommand::Redo);
            return;
        }
        if value == "/settings" {
            self.open_settings();
            return;
        }
        if let Some(note) = value.strip_prefix("# ") {
            if note.trim().is_empty() {
                self.notify("Usage: # note text", self.theme.palette.warning);
            } else {
                self.chat.push_user(value.clone());
                self.send(AgentCommand::AddNote(note.trim().to_string()));
            }
            return;
        }
        if value == "/init" || value == "/init --force" {
            self.send(AgentCommand::InitMemory {
                force: value.contains("--force"),
            });
            return;
        }
        if value == "/memory" {
            self.send(AgentCommand::ShowMemory);
            return;
        }
        if value.starts_with("/memory ") {
            let mut parts = value.split_whitespace();
            let _ = parts.next();
            let action = parts.next().unwrap_or("");
            if action == "merge" || action == "dismiss" {
                let Some(store) = &self.store else {
                    self.notify(
                        "Memory review requires durable state",
                        self.theme.palette.warning,
                    );
                    return;
                };
                let ids = parse_memory_ids(parts);
                let cwd = self.ctx.cwd.clone();
                match action {
                    "merge" => match crate::autolearn::merge_pending(store, &cwd, ids.as_deref()) {
                        Ok(merged) if merged.is_empty() => {
                            self.notify("No pending memories to merge", self.theme.palette.dim);
                        }
                        Ok(merged) => {
                            self.send(AgentCommand::Reload);
                            self.chat.push_info(format!(
                                "Merged {} memory fact(s) into PALICODE.md:\n{}",
                                merged.len(),
                                merged
                                    .iter()
                                    .map(|fact| format!("- {fact}"))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            ));
                            self.notify("Memory merged", self.theme.palette.success);
                        }
                        Err(err) => self.error(format!("memory merge failed: {err:#}")),
                    },
                    _ => match crate::autolearn::dismiss_pending(store, &cwd, ids.as_deref()) {
                        Ok(0) => {
                            self.notify("No pending memories to dismiss", self.theme.palette.dim);
                        }
                        Ok(count) => {
                            self.notify(
                                format!("Dismissed {count} memory candidate(s)"),
                                self.theme.palette.success,
                            );
                        }
                        Err(err) => self.error(format!("memory dismiss failed: {err:#}")),
                    },
                }
            } else {
                self.notify(
                    "Usage: /memory [merge|dismiss] [id|all]",
                    self.theme.palette.warning,
                );
            }
            return;
        }
        if value == "/context" {
            self.send(AgentCommand::ShowContext);
            return;
        }
        if value == "/cost" || value == "/usage" {
            self.chat.push_info(self.cost_report());
            return;
        }
        if value == "/todos" {
            let todos = self
                .ctx
                .todos
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            self.chat.push_info(crate::tools::todo::render_list(&todos));
            return;
        }
        if value == "/fork" {
            let Some(store) = &self.store else {
                self.notify(
                    "Fork requires durable state (database unavailable)",
                    self.theme.palette.warning,
                );
                return;
            };
            match store.fork_session(&self.current_session, None) {
                Ok(fork) => {
                    let meta = SessionMeta {
                        id: fork.id.clone(),
                        title: fork.title.clone(),
                        turns: fork.turns,
                        updated: fork.updated_at,
                    };
                    self.session_meta.push(meta);
                    self.switch_session(fork.id);
                    self.notify("Session forked", self.theme.palette.success);
                }
                Err(err) => self.error(format!("fork failed: {err:#}")),
            }
            return;
        }
        if value == "/share" || value.starts_with("/share ") {
            let mut parts = value.split_whitespace().skip(1);
            let format = match parts.next() {
                Some("json") => ShareFormat::Json,
                Some("markdown") | Some("md") | None => ShareFormat::Markdown,
                Some(other) => {
                    self.notify(
                        format!("Unknown share format '{other}' (markdown|json)"),
                        self.theme.palette.warning,
                    );
                    return;
                }
            };
            let target = parts.next();
            let Some(store) = &self.store else {
                self.notify(
                    "Share requires durable state (database unavailable)",
                    self.theme.palette.warning,
                );
                return;
            };
            let session = match store.get_session(&self.current_session) {
                Ok(Some(session)) => session,
                Ok(None) => {
                    self.notify("Unknown session", self.theme.palette.warning);
                    return;
                }
                Err(err) => {
                    self.error(format!("share failed: {err:#}"));
                    return;
                }
            };
            let messages = match store.load_messages(&self.current_session) {
                Ok(messages) => messages,
                Err(err) => {
                    self.error(format!("share failed: {err:#}"));
                    return;
                }
            };
            let text = match format {
                ShareFormat::Markdown => crate::share::markdown(&session, &messages),
                ShareFormat::Json => match crate::share::json(&session, &messages) {
                    Ok(text) => text,
                    Err(err) => {
                        self.error(format!("share failed: {err:#}"));
                        return;
                    }
                },
            };
            let extension = match format {
                ShareFormat::Markdown => "md",
                ShareFormat::Json => "json",
            };
            let default_name = format!(
                "palicode-{}.{}",
                &self.current_session[..self.current_session.len().min(8)],
                extension
            );
            let target = target.unwrap_or(&default_name);
            match self.ctx.resolve(target) {
                Ok(path) => match std::fs::write(&path, text) {
                    Ok(()) => self.notify(
                        format!("Shared session to {}", path.display()),
                        self.theme.palette.success,
                    ),
                    Err(err) => self.error(format!("share failed: {err}")),
                },
                Err(err) => self.error(format!("share failed: {err:#}")),
            }
            return;
        }
        if value == "/theme" || value.starts_with("/theme ") {
            let name = value.strip_prefix("/theme").map(str::trim).unwrap_or("");
            if name.is_empty() {
                self.chat.push_info(format!(
                    "Themes: {}\nUsage: /theme <name>",
                    Theme::available().join(", ")
                ));
            } else {
                self.theme = Theme::from_name(name);
                self.chat.push_info(format!("Theme: {}", self.theme.name));
            }
            return;
        }
        if value == "/permissions" || value == "/perms" {
            self.open_permissions();
            return;
        }
        if value == "/copy" {
            let transcript = self.chat.transcript_text(&self.tools);
            use std::io::Write;
            let encoded = crate::util::text::base64_encode(transcript.as_bytes());
            let sequence = format!("\x1b]52;c;{encoded}\x07");
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(sequence.as_bytes());
            let _ = stdout.flush();
            self.notify(
                "Transcript copied with OSC 52 (terminal permitting)",
                self.theme.palette.success,
            );
            return;
        }
        if value == "/export" || value.starts_with("/export ") {
            let target = value
                .strip_prefix("/export")
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .unwrap_or("palicode-transcript.md");
            let transcript = self.chat.transcript_text(&self.tools);
            let path = match self.ctx.resolve(target) {
                Ok(path) => path,
                Err(err) => {
                    self.error(format!("export failed: {err:#}"));
                    return;
                }
            };
            match std::fs::write(path, transcript) {
                Ok(()) => self.notify(
                    format!("Exported transcript to {target}"),
                    self.theme.palette.success,
                ),
                Err(err) => self.error(format!("export failed: {err}")),
            }
            return;
        }
        if value == "/search" || value.starts_with("/search ") {
            let query = value.strip_prefix("/search").map(str::trim).unwrap_or("");
            if query.is_empty() {
                self.notify("Usage: /search <text>", self.theme.palette.warning);
                return;
            }
            let matches = self.chat.search(query);
            if matches.is_empty() {
                self.notify("No transcript matches", self.theme.palette.warning);
            } else {
                self.chat.push_info(format!(
                    "{} match(es) for '{query}':\n{}",
                    matches.len(),
                    matches.join("\n")
                ));
            }
            return;
        }
        if value == "/hooks" {
            self.send(AgentCommand::ShowHooks);
            return;
        }
        if value == "/commands" {
            self.send(AgentCommand::ShowCommands);
            return;
        }
        if value == "/skills" {
            self.send(AgentCommand::ShowSkills);
            return;
        }
        if value == "/agents" {
            self.send(AgentCommand::ShowAgents);
            return;
        }
        if value == "/processes" || value == "/ps" {
            self.send(AgentCommand::ShowProcesses);
            return;
        }
        if value == "/reload" {
            self.custom_commands =
                crate::commands::CommandRegistry::load(&self.ctx.cwd, self.config.project_trusted);
            self.skills =
                crate::skills::SkillRegistry::load(&self.ctx.cwd, self.config.project_trusted);
            self.send(AgentCommand::Reload);
            return;
        }
        if value == "/compact" || value.starts_with("/compact ") {
            let focus = value
                .strip_prefix("/compact")
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            self.send(AgentCommand::Compact(focus));
            return;
        }
        if value == "/trust" {
            self.send(AgentCommand::Trust);
            return;
        }
        if value == "/mode" {
            self.notify(
                format!("Approval mode: {}", self.mode),
                self.theme.palette.dim,
            );
            return;
        }
        if let Some(mode) = value.strip_prefix("/mode ") {
            self.set_mode_text(mode);
            return;
        }
        if value == "/effort" {
            self.notify(
                format!(
                    "Reasoning effort: {}",
                    self.effort.as_deref().unwrap_or("provider default")
                ),
                self.theme.palette.dim,
            );
            return;
        }
        if let Some(effort) = value.strip_prefix("/effort ") {
            let effort = effort.trim();
            if matches!(effort, "off" | "default" | "auto" | "none") {
                self.effort = None;
                self.send(AgentCommand::SetEffort(None));
                self.notify(
                    "Reasoning effort: provider default",
                    self.theme.palette.accent,
                );
            } else {
                match crate::config::parse_effort(effort) {
                    Ok(level) => {
                        self.effort = Some(level.clone());
                        self.send(AgentCommand::SetEffort(Some(level.clone())));
                        self.notify(
                            format!("Reasoning effort: {level}"),
                            self.theme.palette.accent,
                        );
                    }
                    Err(err) => self.notify(
                        format!("{err} (low | medium | high | xhigh | max | default)"),
                        self.theme.palette.warning,
                    ),
                }
            }
            return;
        }
        if value == "/plan" {
            self.notify("Usage: /plan <task>", self.theme.palette.warning);
            return;
        }
        if let Some(task) = value.strip_prefix("/plan ") {
            self.start_plan(task.trim());
            return;
        }
        if let Some((skill, arguments)) = self.skills.lookup(&value) {
            let name = skill.name.clone();
            self.record_prompt(&value);
            self.chat.push_user(value.clone());
            self.chat_insert = false;
            self.busy = true;
            self.turn_started = Some(Instant::now());
            self.status_text = "thinking".to_string();
            self.send(AgentCommand::RunSkill { name, arguments });
            return;
        }
        if let Some((command, arguments)) = self.custom_commands.lookup(&value) {
            let name = command.name.clone();
            self.record_prompt(&value);
            self.chat.push_user(value.clone());
            self.chat_insert = false;
            self.busy = true;
            self.turn_started = Some(Instant::now());
            self.status_text = "thinking".to_string();
            self.send(AgentCommand::RunCustom { name, arguments });
            return;
        }
        if value.starts_with('/') {
            self.notify(
                format!("Unknown command '{value}' (try /help)"),
                self.theme.palette.warning,
            );
            return;
        }

        self.record_prompt(&value);
        self.chat.push_user(&value);
        self.chat_insert = false;
        self.busy = true;
        self.turn_started = Some(Instant::now());
        self.status_text = "thinking".to_string();
        self.send(AgentCommand::Submit(value));
    }

    fn start_plan(&mut self, task: &str) {
        if task.is_empty() {
            self.notify("Usage: /plan <task>", self.theme.palette.warning);
            return;
        }
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        self.record_prompt(task);
        self.plan.clear_for_new();
        self.focus_pane(Focus::Plan, false);
        self.busy = true;
        self.turn_started = Some(Instant::now());
        self.chat.push_user(format!("/plan {task}"));
        self.chat.push_info("Planning…");
        self.status_text = "planning".to_string();
        self.send(AgentCommand::GeneratePlan(task.to_string()));
    }

    fn execute_plan(&mut self) {
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        let Some(plan) = self.plan.plan.clone() else {
            self.notify("No plan to execute", self.theme.palette.warning);
            return;
        };
        let selected = self.plan.selected_indices();
        if selected.is_empty() {
            self.notify("Select at least one step", self.theme.palette.warning);
            return;
        }
        self.plan.running = true;
        self.plan.review = false;
        self.busy = true;
        self.turn_started = Some(Instant::now());
        self.focus_pane(Focus::Chat, false);
        self.chat
            .push_info(format!("Executing {} plan step(s)…", selected.len()));
        self.status_text = "executing plan".to_string();
        self.send(AgentCommand::ExecutePlan { plan, selected });
    }

    fn edit_plan_step(&mut self) {
        let Some(plan) = &self.plan.plan else {
            return;
        };
        let Some(step) = plan.steps.get(self.plan.cursor) else {
            return;
        };
        self.overlay = Some(Overlay::PlanEdit(PlanEditState {
            index: self.plan.cursor,
            input: TextInput::with_value(step.description.clone()),
        }));
    }

    fn set_mode_text(&mut self, value: &str) {
        match ApprovalMode::parse(value) {
            Some(mode) => {
                self.send(AgentCommand::SetMode(mode));
                self.notify(format!("Approval mode: {mode}"), self.theme.palette.accent);
            }
            None => self.notify(
                format!(
                    "Invalid mode '{value}' (suggest | auto-edit | full-auto | plan | dont-ask | bypass-permissions)"
                ),
                self.theme.palette.warning,
            ),
        }
    }

    fn open_permissions(&mut self) {
        let mut text = String::new();
        text.push_str(&format!("approval mode: {}\n", self.mode));
        text.push_str(&format!(
            "workspace trust: {}\n",
            if self.config.project_trusted {
                "trusted"
            } else {
                "NOT trusted — project rules/config ignored; run `palicode trust`"
            }
        ));
        text.push_str("\nPrecedence: deny → ask → allow → session approval → mode.\n");
        text.push_str(
            "Built-in safety denials and protected paths (.git, .palicode) always apply.\n\n",
        );
        if self.config.permissions.rules.is_empty()
            && self.config.permissions.allow.is_empty()
            && self.config.permissions.ask.is_empty()
            && self.config.permissions.deny.is_empty()
        {
            text.push_str("(no custom rules)\n");
        }
        for (action, rules) in [
            ("deny", &self.config.permissions.deny),
            ("ask", &self.config.permissions.ask),
            ("allow", &self.config.permissions.allow),
        ] {
            for rule in rules {
                text.push_str(&format!("{action:<5} {rule}\n"));
            }
        }
        for rule in &self.config.permissions.rules {
            let action = match rule.action {
                crate::config::PermissionAction::Allow => "allow",
                crate::config::PermissionAction::Ask => "ask",
                crate::config::PermissionAction::Deny => "deny",
            };
            match &rule.pattern {
                Some(pattern) => {
                    text.push_str(&format!("{action:<5} {}({pattern})\n", rule.tool));
                }
                None => text.push_str(&format!("{action:<5} {}\n", rule.tool)),
            }
        }
        self.overlay = Some(Overlay::Permissions { text, scroll: 0 });
    }

    fn open_models(&mut self) {
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        self.overlay = Some(Overlay::Models(ModelPicker {
            entries: Vec::new(),
            errors: Vec::new(),
            input: TextInput::new(),
            selected: 0,
            loading: true,
            current_provider: self.provider.clone(),
            current_model: self.model.clone(),
        }));
        self.send(AgentCommand::ListAllModels);
    }

    fn open_palette(&mut self) {
        self.overlay = Some(Overlay::Palette(PaletteState {
            input: TextInput::new(),
            selected: 0,
        }));
    }

    fn open_tools(&mut self) {
        self.overlay = Some(Overlay::Tools(ToolsOverlay {
            selected: self.tools.len().saturating_sub(1),
        }));
    }

    fn open_settings(&mut self) {
        let stored = credentials::has_key(credentials::OPENCODE_PROVIDER);
        let env_set = std::env::var("OPENCODE_API_KEY")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        let status = if env_set {
            Some((
                "OPENCODE_API_KEY is set in the environment and takes precedence".to_string(),
                self.theme.palette.warning,
            ))
        } else if stored {
            Some((
                "A key is already stored (hidden)".to_string(),
                self.theme.palette.success,
            ))
        } else {
            Some((
                "No OpenCode key stored yet".to_string(),
                self.theme.palette.dim,
            ))
        };
        self.overlay = Some(Overlay::Settings(SettingsState {
            input: TextInput::new(),
            status,
        }));
    }

    fn close_overlay(&mut self) {
        if let Some(Overlay::Settings(state)) = &mut self.overlay {
            state.input.wipe();
        }
        self.overlay = None;
    }

    fn clear_chat(&mut self) {
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        self.chat.clear();
        self.tools.clear();
        self.chat.invalidate_transcript();
        self.plan = PlanPane::new();
        self.diff = DiffPane::new();
        self.agents = AgentPane::new();
        self.tokens_in = 0;
        self.tokens_out = 0;
        self.cache_read = 0;
        self.cache_write = 0;
        if let Some(meta) = self
            .session_meta
            .iter_mut()
            .find(|meta| meta.id == self.current_session)
        {
            meta.title = "New session".to_string();
            meta.turns = 0;
            meta.updated = now_epoch();
        }
        if let Some(store) = &self.store {
            let _ = store.update_session_meta(&self.current_session, "New session", 0);
            let _ = store.clear_plan(&self.current_session);
        }
        self.send(AgentCommand::ClearHistory);
        self.main_view = MainView::Chat;
        self.focus_pane(Focus::Chat, true);
        self.notify("Conversation cleared", self.theme.palette.dim);
        self.status_text = "ready".to_string();
    }

    pub fn shutdown(&mut self) {
        let title = self.current_session_title();
        let turns = self
            .session_meta
            .iter()
            .find(|meta| meta.id == self.current_session)
            .map(|meta| meta.turns)
            .unwrap_or(0);
        if let Some(store) = &self.store {
            let _ = store.update_session_meta(&self.current_session, &title, turns);
            if let Some(plan) = &self.plan.plan {
                let _ = store.save_plan(&self.current_session, plan);
            }
            let _ = store.set_status(&self.current_session, SESSION_IDLE);
        }
        if self.config.general.handoff_on_exit
            && (self.plan.plan.is_some()
                || self
                    .chat
                    .items
                    .iter()
                    .any(|item| matches!(item, ChatItem::User(_))))
            && let Err(err) = self.write_handoff()
        {
            eprintln!("warning: cannot write HANDOFF.md: {err:#}");
        }
    }

    fn write_handoff(&self) -> Result<()> {
        let goal = self
            .plan
            .plan
            .as_ref()
            .map(|plan| plan.goal.clone())
            .or_else(|| {
                self.chat.items.iter().find_map(|item| match item {
                    ChatItem::User(text) => Some(text.clone()),
                    _ => None,
                })
            })
            .unwrap_or_else(|| "(not recorded)".to_string());

        let mut content = String::new();
        content.push_str("# palicode handoff\n\n");
        content.push_str(&format!(
            "Session: {} (`{}`)\n",
            self.current_session_title(),
            self.current_session
        ));
        content.push_str(&format!("Provider: {} / {}\n", self.provider, self.model));
        content.push_str(&format!("Working directory: {}\n", self.ctx.cwd.display()));
        content.push_str(&format!("Approval mode: {}\n\n", self.mode));
        content.push_str("## Goal\n\n");
        content.push_str(&goal);
        content.push_str("\n\n");

        if let Some(plan) = &self.plan.plan {
            content.push_str("## Plan\n\n");
            for (index, step) in plan.steps.iter().enumerate() {
                content.push_str(&format!(
                    "{:>2}. {} {}\n",
                    index + 1,
                    step.status.icon(),
                    step.description
                ));
            }
            content.push('\n');
        }

        content.push_str("## Recent conversation\n\n");
        let recent: Vec<&ChatItem> = self
            .chat
            .items
            .iter()
            .filter(|item| matches!(item, ChatItem::User(_) | ChatItem::Assistant(_)))
            .rev()
            .take(8)
            .collect();
        for item in recent.into_iter().rev() {
            match item {
                ChatItem::User(text) => {
                    content.push_str("**user:** ");
                    content.push_str(&truncate_chars(text, 1_200));
                    content.push_str("\n\n");
                }
                ChatItem::Assistant(text) => {
                    content.push_str("**assistant:** ");
                    content.push_str(&truncate_chars(text, 1_200));
                    content.push_str("\n\n");
                }
                _ => {}
            }
        }

        content.push_str("## Tools\n\n");
        for tool in self.tools.iter().rev().take(12).rev() {
            content.push_str(&format!(
                "- {} {} {}\n",
                if tool.output.is_empty() {
                    "·"
                } else if tool.is_error {
                    "✗"
                } else {
                    "✓"
                },
                tool.name,
                one_line(&tool.arguments, 160)
            ));
        }
        content.push('\n');

        content.push_str("## Resume\n\n");
        content.push_str(&format!(
            "```bash\npalicode resume {}\n```\n",
            self.current_session
        ));

        let path = self.ctx.cwd.join("HANDOFF.md");
        std::fs::write(&path, content)
            .with_context(|| format!("cannot write {}", path.display()))?;
        if let Some(store) = &self.store {
            let _ = store.save_handoff(&self.current_session, &path.display().to_string(), &goal);
        }
        Ok(())
    }

    fn current_session_title(&self) -> String {
        self.session_meta
            .iter()
            .find(|meta| meta.id == self.current_session)
            .map(|meta| meta.title.clone())
            .unwrap_or_else(|| "Session".to_string())
    }

    fn record_prompt(&mut self, prompt: &str) {
        let prompt = prompt.trim();
        if !prompt.is_empty() && self.prompt_history.last().map(String::as_str) != Some(prompt) {
            self.prompt_history.push(prompt.to_string());
            if self.prompt_history.len() > 500 {
                self.prompt_history.remove(0);
            }
        }
        self.history_cursor = None;
        if let Some(meta) = self
            .session_meta
            .iter_mut()
            .find(|meta| meta.id == self.current_session)
        {
            let first = meta.turns == 0;
            meta.turns += 1;
            if first || meta.title == "New session" {
                meta.title = truncate_chars(&one_line(prompt, 48), 48);
            }
            meta.updated = now_epoch();
            if let Some(store) = &self.store {
                let _ = store.update_session_meta(&self.current_session, &meta.title, meta.turns);
            }
        }
    }

    fn open_tasks(&mut self) {
        let Some(store) = &self.store else {
            self.notify(
                "Tasks require durable state (database unavailable)",
                self.theme.palette.warning,
            );
            return;
        };
        match store.list_tasks(&self.current_session) {
            Ok(tasks) if tasks.is_empty() => self.notify(
                "No tasks yet — generate a plan first",
                self.theme.palette.warning,
            ),
            Ok(tasks) => {
                self.overlay = Some(Overlay::Tasks(TaskListState { tasks, selected: 0 }));
            }
            Err(err) => self.error(format!("cannot load tasks: {err:#}")),
        }
    }

    fn persist_plan(&self) {
        if let (Some(store), Some(plan)) = (&self.store, &self.plan.plan) {
            let _ = store.save_plan(&self.current_session, plan);
        }
    }

    fn stash_current_state(&mut self) {
        if let Some(store) = &self.store
            && let Some(plan) = &self.plan.plan
        {
            let _ = store.save_plan(&self.current_session, plan);
        }
        let state = SessionUiState {
            chat: std::mem::replace(&mut self.chat, ChatState::new()),
            tools: std::mem::take(&mut self.tools),
            plan: std::mem::replace(&mut self.plan, PlanPane::new()),
            diff: std::mem::replace(&mut self.diff, DiffPane::new()),
            agents: std::mem::replace(&mut self.agents, AgentPane::new()),
            tokens_in: self.tokens_in,
            tokens_out: self.tokens_out,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        };
        self.session_states
            .insert(self.current_session.clone(), state);
    }

    fn install_ui_state(&mut self, state: SessionUiState) {
        self.chat = state.chat;
        self.tools = state.tools;
        self.plan = state.plan;
        self.diff = state.diff;
        self.agents = state.agents;
        self.tokens_in = state.tokens_in;
        self.tokens_out = state.tokens_out;
        self.cache_read = state.cache_read;
        self.cache_write = state.cache_write;
    }

    fn new_session(&mut self) {
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        let previous = self.current_session.clone();
        if let Some(store) = &self.store {
            let _ = store.set_status(&previous, SESSION_IDLE);
        }
        self.stash_current_state();
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_epoch();
        if let Some(store) = &self.store {
            let record = SessionRecord {
                id: id.clone(),
                title: "New session".to_string(),
                provider: self.provider.clone(),
                model: self.model.clone(),
                cwd: self.ctx.cwd.display().to_string(),
                status: SESSION_ACTIVE.to_string(),
                turns: 0,
                created_at: now,
                updated_at: now,
            };
            let _ = store.insert_session(&record);
        }
        self.current_session = id.clone();
        self.session_meta.push(SessionMeta {
            id: id.clone(),
            title: "New session".to_string(),
            turns: 0,
            updated: now,
        });
        self.session_cursor = self.session_meta.len() - 1;
        if let Ok(mut todos) = self.ctx.todos.lock() {
            todos.clear();
        }
        self.install_ui_state(SessionUiState::default());
        self.input.clear();
        self.hovered_session = None;
        self.send(AgentCommand::NewSession(id));
        self.overlay = None;
        self.focus_pane(Focus::Chat, true);
        self.turn_started = None;
        self.status_text = "ready".to_string();
        self.chat.push_info("New session");
        self.notify("New session created", self.theme.palette.dim);
    }

    fn switch_session(&mut self, id: String) {
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        if id == self.current_session {
            self.overlay = None;
            return;
        }
        let title = self
            .session_meta
            .iter()
            .find(|meta| meta.id == id)
            .map(|meta| meta.title.clone())
            .unwrap_or_else(|| "Session".to_string());
        let previous = self.current_session.clone();
        if let Some(store) = &self.store {
            let _ = store.set_status(&previous, SESSION_IDLE);
            let _ = store.set_active_session(&id);
        }
        self.stash_current_state();
        if !self.session_states.contains_key(&id)
            && let Some(store) = &self.store
            && let Ok(messages) = store.load_messages(&id)
        {
            let (chat, tools) = ChatState::restore(&messages);
            let mut plan = PlanPane::new();
            if let Ok(Some(saved_plan)) = store.load_plan(&id) {
                plan.set_plan(saved_plan);
                plan.review = false;
                plan.running = false;
                plan.pending = false;
            }
            self.session_states.insert(
                id.clone(),
                SessionUiState {
                    chat,
                    tools,
                    plan,
                    diff: DiffPane::new(),
                    agents: AgentPane::new(),
                    tokens_in: 0,
                    tokens_out: 0,
                    cache_read: 0,
                    cache_write: 0,
                },
            );
        }
        self.current_session = id.clone();
        self.session_cursor = self
            .session_meta
            .iter()
            .position(|meta| meta.id == id)
            .unwrap_or(0);
        let stored_todos = self
            .store
            .as_ref()
            .and_then(|store| store.load_todos(&id).ok())
            .unwrap_or_default();
        if let Ok(mut todos) = self.ctx.todos.lock() {
            *todos = stored_todos;
        }
        let state = self.session_states.remove(&id).unwrap_or_default();
        self.install_ui_state(state);
        self.input.clear();
        self.hovered_session = None;
        self.send(AgentCommand::SwitchSession(id));
        if let Some(meta) = self
            .session_meta
            .iter_mut()
            .find(|meta| meta.id == self.current_session)
        {
            meta.updated = now_epoch();
        }
        self.overlay = None;
        self.focus_pane(Focus::Chat, false);
        self.turn_started = None;
        self.status_text = "ready".to_string();
        self.chat.push_info(format!("Switched to session: {title}"));
        self.notify("Session switched", self.theme.palette.success);
    }

    fn delete_session(&mut self, id: String) {
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        if id == self.current_session {
            self.notify(
                "Switch to another session before deleting this one",
                self.theme.palette.warning,
            );
            return;
        }
        self.session_meta.retain(|meta| meta.id != id);
        self.session_states.remove(&id);
        self.hovered_session = None;
        if let Some(store) = &self.store {
            let _ = store.delete_session(&id);
        }
        self.send(AgentCommand::DeleteSession(id));
        self.session_cursor = self
            .session_cursor
            .min(self.session_meta.len().saturating_sub(1));
        self.notify("Session deleted", self.theme.palette.dim);
    }

    fn focus_pane(&mut self, focus: Focus, insert: bool) {
        if focus == Focus::Sessions {
            self.show_sidebar = true;
        }
        if matches!(focus, Focus::Plan | Focus::Agents) {
            self.show_rail = true;
        }
        self.focus = focus;
        match focus {
            Focus::Chat => {
                self.main_view = MainView::Chat;
                self.chat_insert = insert;
            }
            Focus::Diff => {
                self.main_view = MainView::Diff;
                self.chat_insert = false;
            }
            _ => {
                self.chat_insert = false;
            }
        }
    }

    fn plan_visible(&self) -> bool {
        self.plan.pending || self.plan.plan.is_some()
    }

    fn focus_sessions(&mut self) {
        self.session_cursor = self
            .session_meta
            .iter()
            .position(|meta| meta.id == self.current_session)
            .unwrap_or_else(|| {
                self.session_cursor
                    .min(self.session_meta.len().saturating_sub(1))
            });
        self.focus_pane(Focus::Sessions, false);
    }

    fn perform_action(&mut self, action: Action) {
        match action {
            Action::PlanTask => {
                self.focus_pane(Focus::Chat, true);
                self.input.set("/plan ");
            }
            Action::PickModel => self.open_models(),
            Action::Settings => self.open_settings(),
            Action::Sessions => self.focus_sessions(),
            Action::NewSession => self.new_session(),
            Action::Tasks => self.open_tasks(),
            Action::Focus(focus) => self.focus_pane(focus, focus == Focus::Chat),
            Action::ToolLog => self.open_tools(),
            Action::ToggleDiffMode => {
                self.diff.toggle_mode();
                self.notify("Diff mode toggled", self.theme.palette.dim);
            }
            Action::ToggleTheme => {
                self.theme.toggle();
                self.notify(
                    format!(
                        "Theme: {}",
                        if self.theme.mode == crate::ui::theme::ThemeMode::Dark {
                            "dark"
                        } else {
                            "light"
                        }
                    ),
                    self.theme.palette.dim,
                );
            }
            Action::Mode(mode) => {
                self.send(AgentCommand::SetMode(mode));
                self.notify(format!("Approval mode: {mode}"), self.theme.palette.accent);
            }
            Action::CustomCommand(name) | Action::Skill(name) => {
                self.input.set(format!("/{name} "));
                self.chat_insert = true;
                self.focus_pane(Focus::Chat, false);
                self.notify(
                    format!("Type arguments for /{name} and press Enter"),
                    self.theme.palette.dim,
                );
            }
            Action::Provider(name) => {
                if self.busy {
                    self.notify(
                        "Wait for the current turn to finish",
                        self.theme.palette.warning,
                    );
                } else {
                    self.send(AgentCommand::SetProvider(name.clone()));
                    self.notify(
                        format!("Switching provider to {name}…"),
                        self.theme.palette.accent,
                    );
                }
            }
            Action::ClearChat => self.clear_chat(),
            Action::Help => self.overlay = Some(Overlay::Help),
            Action::Quit => self.should_quit = true,
        }
    }

    fn actions(&self) -> Vec<Action> {
        let mut actions = vec![
            Action::PlanTask,
            Action::PickModel,
            Action::Settings,
            Action::Sessions,
            Action::NewSession,
            Action::Tasks,
            Action::Focus(Focus::Chat),
            Action::Focus(Focus::Plan),
            Action::Focus(Focus::Diff),
            Action::Focus(Focus::Agents),
            Action::ToolLog,
            Action::ToggleDiffMode,
            Action::ToggleTheme,
            Action::Mode(ApprovalMode::Suggest),
            Action::Mode(ApprovalMode::AutoEdit),
            Action::Mode(ApprovalMode::FullAuto),
            Action::Mode(ApprovalMode::Plan),
            Action::Mode(ApprovalMode::DontAsk),
            Action::Mode(ApprovalMode::BypassPermissions),
            Action::ClearChat,
            Action::Help,
            Action::Quit,
        ];
        for command in self.custom_commands.list() {
            actions.push(Action::CustomCommand(command.name.clone()));
        }
        for skill in self.skills.list() {
            actions.push(Action::Skill(skill.name.clone()));
        }
        for provider in self.config.enabled_providers() {
            if provider.name != self.provider {
                actions.push(Action::Provider(provider.name.clone()));
            }
        }
        actions
    }

    fn filtered_actions(&self, query: &str) -> Vec<Action> {
        let query = query.trim().to_ascii_lowercase();
        let mut actions: Vec<(i32, Action)> = self
            .actions()
            .into_iter()
            .filter_map(|action| {
                let label = action.label().to_ascii_lowercase();
                fuzzy_score(&label, &query).map(|score| (score, action))
            })
            .collect();
        actions.sort_by_key(|left| std::cmp::Reverse(left.0));
        actions.into_iter().map(|(_, action)| action).collect()
    }

    pub fn set_interrupt_token(&mut self, token: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.interrupt = token;
    }

    fn send(&self, command: AgentCommand) {
        let _ = self.agent_tx.send(command);
    }

    fn terminal_notify(&self) {
        use std::io::Write;
        let mut stdout = std::io::stdout();
        // OSC 9 works in iTerm2, kitty, WezTerm, and many others; BEL is the
        // universal fallback for terminals that ignore OSC notifications.
        let _ = stdout.write_all(b"\x1b]9;palicode needs attention\x07");
        let _ = stdout.write_all(b"\x07");
        let _ = stdout.flush();
    }

    fn notify(&mut self, text: impl Into<String>, color: Color) {
        self.toast = Some(Toast {
            text: text.into(),
            color,
            expires: Instant::now() + Duration::from_secs(4),
        });
        self.dirty = true;
    }

    fn error(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.chat.push_error(&text);
        self.status_text = "error".to_string();
        self.notify(text, self.theme.palette.error);
    }

    fn on_ui_message(&mut self, message: UiMessage) {
        match message {
            UiMessage::Agent(event) => self.on_agent_event(event),
            UiMessage::Bus(event) => self.on_bus_event(event),
            UiMessage::Approval { request, reply } => {
                self.terminal_notify();
                self.close_overlay();
                self.approval = Some(ApprovalModal {
                    request,
                    reply,
                    scroll: 0,
                });
                self.status_text = "approval required".to_string();
            }
            UiMessage::Question { request, reply } => {
                self.terminal_notify();
                self.close_overlay();
                let selected = if request.choices.is_empty() {
                    usize::MAX
                } else {
                    0
                };
                self.question = Some(QuestionModal {
                    request,
                    reply,
                    selected,
                    input: TextInput::new(),
                });
                self.status_text = "question from agent".to_string();
            }
            UiMessage::ModelGroups {
                current_provider,
                current_model,
                groups,
            } => {
                let mut entries = Vec::new();
                let mut errors = Vec::new();
                for group in groups {
                    if let Some(error) = &group.error {
                        errors.push(format!("{}: {error}", group.provider));
                    }
                    if !group.has_credentials && group.error.is_none() {
                        errors.push(format!(
                            "{}: no API key (models listed; chat needs a key)",
                            group.provider
                        ));
                    }
                    for model in group.models {
                        entries.push(ModelChoice {
                            current: group.provider == current_provider && model == current_model,
                            provider: group.provider.clone(),
                            model,
                            needs_key: !group.has_credentials,
                        });
                    }
                }
                entries.sort_by(|left, right| {
                    left.provider
                        .cmp(&right.provider)
                        .then_with(|| left.model.cmp(&right.model))
                });
                if let Some(Overlay::Models(picker)) = &mut self.overlay {
                    picker.entries = entries;
                    picker.errors = errors;
                    picker.loading = false;
                    picker.selected = 0;
                    picker.current_provider = current_provider;
                    picker.current_model = current_model;
                }
            }
            UiMessage::ModelChanged { provider, model } => {
                self.provider = provider;
                self.model = model;
                self.overlay = None;
                self.chat
                    .push_info(format!("Model: {} / {}", self.provider, self.model));
                self.notify("Model switched", self.theme.palette.success);
            }
            UiMessage::ProviderChanged { provider, model } => {
                self.provider = provider;
                self.model = model;
                self.overlay = None;
                self.chat
                    .push_info(format!("Provider: {} / {}", self.provider, self.model));
                self.notify("Provider switched", self.theme.palette.success);
            }
            UiMessage::ModeChanged(mode) => {
                self.mode = mode;
                self.chat.push_info(format!("Approval mode: {mode}"));
                self.notify(format!("Approval mode: {mode}"), self.theme.palette.accent);
            }
            UiMessage::Status(text) => self.status_text = text,
            UiMessage::StatusLine(line) => self.status_line = line,
            UiMessage::Error(text) => {
                if let Some(Overlay::Models(picker)) = &mut self.overlay {
                    picker.loading = false;
                }
                self.terminal_notify();
                self.error(text);
            }
            UiMessage::TurnFinished => {
                self.terminal_notify();
                self.busy = false;
                self.turn_started = None;
                self.chat.end_streaming();
                if let Some(store) = &self.store
                    && let Ok(todos) = self.ctx.todos.lock()
                {
                    let _ = store.save_todos(&self.current_session, &todos);
                }
                if self.plan.pending {
                    self.plan.pending = false;
                }
                if self.focus == Focus::Plan && !self.plan_visible() {
                    self.focus_pane(Focus::Chat, false);
                }
                if self.status_text != "ready" {
                    self.status_text = "ready".to_string();
                }
                self.send(AgentCommand::RefreshStatusLine);
            }
            UiMessage::PlanFinished(outcome) => {
                self.plan.finish();
                let verification = match outcome.verified {
                    Some(true) => " · verified",
                    Some(false) => " · verification failed",
                    None => "",
                };
                let summary = format!(
                    "Plan: {} done, {} failed, {} skipped{verification}",
                    outcome.done, outcome.failed, outcome.skipped
                );
                let failed = outcome.failed > 0 || outcome.verified == Some(false);
                self.notify(
                    summary,
                    if failed {
                        self.theme.palette.error
                    } else {
                        self.theme.palette.success
                    },
                );
                if failed {
                    self.focus_pane(Focus::Plan, false);
                }
            }
        }
        self.dirty = true;
    }

    fn on_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(delta) => {
                self.chat.append_delta(&delta);
                self.status_text = "streaming".to_string();
            }
            AgentEvent::ReasoningDelta(delta) => {
                self.chat.append_reasoning(&delta);
                self.status_text = "thinking".to_string();
            }
            AgentEvent::AssistantMessage => {
                self.chat.end_streaming();
            }
            AgentEvent::ToolCall {
                id,
                name,
                arguments,
            } => {
                self.tools.push(ToolLogEntry {
                    id,
                    name: name.clone(),
                    arguments,
                    output: String::new(),
                    is_error: false,
                    duration_ms: None,
                    expanded: false,
                });
                let index = self.tools.len() - 1;
                self.chat.push_tool(index);
                self.chat.invalidate_transcript();
                self.status_text = format!("tool: {name}");
            }
            AgentEvent::ToolResult {
                id,
                name,
                output,
                is_error,
                duration_ms,
                ..
            } => {
                let index = self
                    .tools
                    .iter()
                    .rposition(|tool| tool.id == id && tool.output.is_empty())
                    .or_else(|| self.tools.iter().rposition(|tool| tool.id == id));
                match index {
                    Some(index) => {
                        let tool = &mut self.tools[index];
                        tool.output = output;
                        tool.is_error = is_error;
                        tool.duration_ms = Some(duration_ms);
                    }
                    None => {
                        self.tools.push(ToolLogEntry {
                            id,
                            name: name.clone(),
                            arguments: String::new(),
                            output,
                            is_error,
                            duration_ms: Some(duration_ms),
                            expanded: false,
                        });
                        let index = self.tools.len() - 1;
                        self.chat.push_tool(index);
                    }
                }
                self.chat.invalidate_transcript();
                self.status_text = format!("tool: {name}");
            }
            AgentEvent::PermissionDenied { tool, reason } => {
                self.status_text = format!("denied: {tool}");
                self.notify(format!("{tool}: {reason}"), self.theme.palette.error);
            }
            AgentEvent::Status(text) => {
                self.chat.push_info(text.clone());
                self.status_text = text;
            }
            AgentEvent::Diff { tool, diff } => match self.diff.ingest(&tool, &diff) {
                Ok(count) => {
                    self.main_view = MainView::Diff;
                    self.focus_pane(Focus::Diff, false);
                    self.status_text = format!("diff: {count} file(s)");
                }
                Err(err) => {
                    self.chat
                        .push_error(format!("could not parse diff: {err:#}"));
                }
            },
            AgentEvent::Usage(usage) => {
                self.tokens_in = self.tokens_in.saturating_add(usage.prompt_tokens);
                self.tokens_out = self.tokens_out.saturating_add(usage.completion_tokens);
                self.cache_read = self.cache_read.saturating_add(usage.cache_read_tokens);
                self.cache_write = self.cache_write.saturating_add(usage.cache_write_tokens);
            }
            AgentEvent::ResponseStats {
                duration_ms,
                completion_tokens,
                estimated,
                model,
            } => {
                let index = self
                    .chat
                    .streaming
                    .or_else(|| self.chat.last_assistant_index());
                if let Some(index) = index {
                    self.chat.set_assistant_stats(
                        index,
                        ReplyStats {
                            duration_ms,
                            completion_tokens,
                            estimated,
                            model,
                        },
                    );
                }
            }
            AgentEvent::StepLimit { steps } => {
                self.chat
                    .push_error(format!("step limit reached ({steps} steps)"));
            }
        }
        self.dirty = true;
    }

    fn on_bus_event(&mut self, event: Event) {
        match event {
            Event::Plan(plan) => {
                let is_new = self
                    .plan
                    .plan
                    .as_ref()
                    .map(|current| current.title != plan.title || current.goal != plan.goal)
                    .unwrap_or(true);
                let title = plan.title.clone();
                self.plan.set_plan(plan);
                if is_new {
                    self.focus_pane(Focus::Plan, false);
                    self.status_text = "plan ready".to_string();
                    self.chat.push_info(format!("Plan ready: {title}"));
                    self.notify(
                        "Plan ready — review, then Enter to execute",
                        self.theme.palette.warning,
                    );
                }
            }
            Event::PlanStep {
                index,
                status,
                description,
            } => {
                self.plan.update_step(index, status);
                if let Some(store) = &self.store {
                    let _ = store.update_task_status(&self.current_session, index, status);
                }
                if status == crate::agent::plan::StepStatus::Running {
                    self.status_text = format!("plan step: {description}");
                }
            }
            Event::PlanComplete {
                done,
                failed,
                skipped,
            } => {
                self.plan.finish();
                let summary =
                    format!("Plan finished: {done} done, {failed} failed, {skipped} skipped");
                self.chat.push_info(summary.clone());
                self.notify(
                    summary,
                    if failed > 0 {
                        self.theme.palette.error
                    } else {
                        self.theme.palette.success
                    },
                );
                if failed > 0 {
                    self.focus_pane(Focus::Plan, false);
                }
            }
            Event::Subagent {
                description,
                state,
                message,
            } => {
                self.agents.update(description, state, message);
            }
            Event::SubagentTranscript {
                description,
                lines,
                path,
            } => {
                self.agents.set_transcript(description, lines, path);
            }
            Event::Status(text) => {
                self.status_text = text;
            }
            Event::Error(text) => {
                self.chat.push_error(text.clone());
                self.status_text = "error".to_string();
                self.notify(text, self.theme.palette.error);
            }
            Event::Agent(_) => {}
        }
        self.dirty = true;
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        frame.render_widget(
            Block::default().style(Style::default().bg(self.theme.palette.bg)),
            area,
        );

        if area.width < 60 || area.height < 16 {
            let message = Paragraph::new("Terminal too small (minimum 60×16)")
                .style(Style::default().fg(self.theme.palette.warning))
                .alignment(ratatui::layout::Alignment::Center);
            let popup = popup_rect(area, 80, 20);
            frame.render_widget(Clear, popup);
            frame.render_widget(message, popup);
            return;
        }

        let outer = Layout::vertical([Constraint::Min(10), Constraint::Length(1)]).split(area);
        let chrome = chrome_visibility(area.width, self.show_sidebar, self.show_rail);
        let sidebar_width = (area.width / 5).clamp(18, 32);
        let rail_width = (area.width / 5).clamp(20, 40);
        let mut constraints = Vec::new();
        if chrome.sidebar {
            constraints.push(Constraint::Length(sidebar_width));
            constraints.push(Constraint::Length(1));
        }
        constraints.push(Constraint::Min(30));
        if chrome.rail {
            constraints.push(Constraint::Length(1));
            constraints.push(Constraint::Length(rail_width));
        }
        let columns = Layout::horizontal(constraints).split(outer[0]);

        let mut cursor = 0usize;
        let sessions = if chrome.sidebar {
            let rect = columns[cursor];
            cursor += 2;
            rect
        } else {
            Rect::default()
        };
        let chat_area = columns[cursor];
        cursor += 1;
        let rail = if chrome.rail {
            let rect = columns[cursor + 1];
            cursor += 2;
            rect
        } else {
            Rect::default()
        };
        let _ = cursor;

        let mut separator_indices = Vec::new();
        if chrome.sidebar {
            separator_indices.push(1usize);
        }
        if chrome.rail {
            separator_indices.push(if chrome.sidebar { 3 } else { 1 });
        }
        let separator: Vec<Line> = (0..outer[0].height)
            .map(|_| {
                Line::from(Span::styled(
                    "│",
                    Style::default().fg(self.theme.palette.border),
                ))
            })
            .collect();
        for index in separator_indices {
            if let Some(column) = columns.get(index) {
                frame.render_widget(Paragraph::new(Text::from(separator.clone())), *column);
            }
        }

        self.layout = LayoutAreas {
            sessions,
            chat: chat_area,
            plan: Rect::default(),
            todos: Rect::default(),
            agents: rail,
            input: Rect::default(),
            new_session: Rect::default(),
            status: outer[1],
        };
        if chrome.sidebar {
            self.render_sessions_sidebar(frame, sessions);
        }
        match self.main_view {
            MainView::Chat => self.render_main_chat(frame, chat_area),
            MainView::Diff => self.render_diff(frame, chat_area),
        }
        if chrome.rail {
            let has_todos = self
                .ctx
                .todos
                .lock()
                .map(|todos| !todos.is_empty())
                .unwrap_or(false);
            if self.plan_visible() && has_todos {
                let right = Layout::vertical([
                    Constraint::Percentage(50),
                    Constraint::Percentage(25),
                    Constraint::Percentage(25),
                ])
                .split(rail);
                self.layout.plan = right[0];
                self.layout.todos = right[1];
                self.layout.agents = right[2];
                self.render_plan(frame, right[0]);
                self.render_todos(frame, right[1]);
                self.render_agents(frame, right[2]);
            } else if self.plan_visible() {
                let right =
                    Layout::vertical([Constraint::Percentage(58), Constraint::Percentage(42)])
                        .split(rail);
                self.layout.plan = right[0];
                self.layout.agents = right[1];
                self.render_plan(frame, right[0]);
                self.render_agents(frame, right[1]);
            } else if has_todos {
                let right =
                    Layout::vertical([Constraint::Percentage(62), Constraint::Percentage(38)])
                        .split(rail);
                self.layout.todos = right[0];
                self.layout.agents = right[1];
                self.render_todos(frame, right[0]);
                self.render_agents(frame, right[1]);
            } else {
                self.render_agents(frame, rail);
            }
        }
        self.render_status(frame, outer[1]);

        if let Some(overlay) = &self.overlay {
            match overlay {
                Overlay::Help => self.render_help(frame),
                Overlay::Palette(state) => self.render_palette(frame, state),
                Overlay::Models(picker) => self.render_models(frame, picker),
                Overlay::Tools(state) => self.render_tools(frame, state),
                Overlay::PlanEdit(state) => self.render_plan_edit(frame, state),
                Overlay::Settings(state) => self.render_settings(frame, state),
                Overlay::Tasks(state) => self.render_tasks(frame, state),
                Overlay::Permissions { text, scroll } => {
                    self.render_info(frame, "Permissions", text, *scroll)
                }
                Overlay::Mentions(state) => self.render_mentions(frame, state),
                Overlay::Commands(state) => self.render_commands(frame, state),
            }
        }

        if self.approval.is_some() {
            self.render_approval(frame);
        }
        if self.question.is_some() {
            self.render_question(frame);
        }
    }

    fn render_sessions_sidebar(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Sessions;
        let inner = pane(frame, area, "Project", focused, &self.theme);
        let sections = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

        let project = self
            .ctx
            .cwd
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.ctx.cwd.display().to_string());
        frame.render_widget(
            Paragraph::new(Text::from(vec![
                Line::from(Span::styled(
                    truncate_chars(&project, sections[0].width as usize),
                    Style::default()
                        .fg(self.theme.palette.accent)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    truncate_chars(
                        &self.ctx.cwd.display().to_string(),
                        sections[0].width as usize,
                    ),
                    self.theme.dim(),
                )),
            ])),
            sections[0],
        );
        let header =
            Layout::horizontal([Constraint::Min(1), Constraint::Length(3)]).split(sections[1]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_chars(
                    &format!("Sessions · {}", self.session_meta.len()),
                    header[0].width as usize,
                ),
                self.theme.dim(),
            ))),
            header[0],
        );
        self.layout.new_session = header[1];
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " + ",
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD),
            )))
            .alignment(ratatui::layout::Alignment::Center),
            header[1],
        );

        let selected = if focused {
            self.session_cursor
        } else {
            self.session_meta
                .iter()
                .position(|meta| meta.id == self.current_session)
                .unwrap_or(0)
        };
        let height = sections[2].height as usize;
        let offset = selected.saturating_sub(height.saturating_sub(1));
        let available = sections[2].width.saturating_sub(2) as usize;
        let mut lines = Vec::new();
        for (index, meta) in self
            .session_meta
            .iter()
            .enumerate()
            .skip(offset)
            .take(height)
        {
            let current = meta.id == self.current_session;
            let is_selected = focused && index == self.session_cursor;
            let style = if is_selected {
                Style::default()
                    .bg(self.theme.palette.selection_bg)
                    .fg(self.theme.palette.fg)
            } else if current {
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                self.theme.text()
            };
            let age = now_epoch().saturating_sub(meta.updated).max(0);
            let when = if age < 60 {
                format!("{age}s")
            } else if age < 3_600 {
                format!("{}m", age / 60)
            } else {
                format!("{}h", age / 3_600)
            };
            let label = format!("{}  ({}t, {when})", meta.title, meta.turns);
            let animate =
                self.hovered_session == Some(index) || (focused && self.session_cursor == index);
            let shown = if animate {
                marquee_text(&label, self.marquee_tick, available)
            } else {
                truncate_chars(&label, available)
            };
            lines.push(Line::from(Span::styled(
                format!("{} {shown}", if current { "*" } else { " " }),
                style,
            )));
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled("No sessions", self.theme.dim())));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[2]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "n new · Enter open · d delete",
                self.theme.dim(),
            ))),
            sections[3],
        );
    }

    fn render_main_chat(&mut self, frame: &mut Frame, area: Rect) {
        if !self.chat.has_conversation() && self.main_view == MainView::Chat {
            self.render_welcome(frame, area);
            return;
        }

        let input_height = self.input_height(area.width.saturating_sub(2) as usize);
        let sections =
            Layout::vertical([Constraint::Min(3), Constraint::Length(input_height)]).split(area);
        self.layout.input = sections[1];
        let focused = self.focus == Focus::Chat;
        let title = if focused && self.chat_insert {
            "Chat · INSERT"
        } else if focused {
            "Chat · NORMAL"
        } else if self.diff.files.is_empty() {
            "Chat"
        } else {
            "Chat · d: diff"
        };
        let inner = pane(frame, sections[0], title, focused, &self.theme);
        self.chat.viewport_height = inner.height;
        let lines =
            self.chat
                .build_lines(inner.width.max(1), &self.tools, &self.theme, &self.syntax);
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .style(self.theme.text())
                .scroll((self.chat.scroll, 0)),
            inner,
        );
        self.render_input(
            frame,
            sections[1],
            focused && self.chat_insert,
            "Ask anything, or /plan <task>…",
        );
        self.render_input_meta(frame, sections[1]);
    }

    fn render_welcome(&mut self, frame: &mut Frame, area: Rect) {
        let rows = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(
                self.input_height((area.width as usize * 64 / 100).saturating_sub(2)),
            ),
            Constraint::Length(2),
            Constraint::Fill(1),
        ])
        .split(area);

        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "palicode",
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD),
            )))
            .alignment(ratatui::layout::Alignment::Center),
            rows[1],
        );
        let centered = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Percentage(64),
            Constraint::Fill(1),
        ])
        .split(rows[3]);
        self.layout.input = centered[1];
        self.render_input(
            frame,
            centered[1],
            self.focus == Focus::Chat && self.chat_insert,
            "Ask palicode…  (/plan <task>)",
        );
        self.render_input_meta(frame, centered[1]);
    }

    fn estimated_cost(&self) -> f64 {
        crate::model_catalog::estimate_cost_for(
            Some(&self.provider),
            &self.model,
            crate::model_catalog::TokenUsage {
                input: self.tokens_in,
                output: self.tokens_out,
                cache_read: self.cache_read,
                cache_write: self.cache_write,
            },
            self.config.general.input_cost_per_mtok,
            self.config.general.output_cost_per_mtok,
        )
    }

    fn cost_report(&self) -> String {
        let cost = self.estimated_cost();
        let used = self.tokens_in.saturating_add(self.tokens_out);
        let window = crate::token::context_window_with_override(
            &self.provider,
            &self.model,
            self.config.general.context_window,
        );
        let percent = used
            .saturating_mul(100)
            .checked_div(window)
            .unwrap_or(0)
            .min(100);
        let pricing = crate::model_catalog::format_pricing_for(
            Some(&self.provider),
            &self.model,
            self.config.general.input_cost_per_mtok,
            self.config.general.output_cost_per_mtok,
        );
        format!(
            "Session usage\n  input:   {} tokens\n  output:  {} tokens\n  cache:   {} read · {} write\n  total:   {} tokens\n  context: {} / {} tokens ({}%)\n  pricing: {}\n  cost:    ${cost:.4}",
            format_tokens(self.tokens_in),
            format_tokens(self.tokens_out),
            format_tokens(self.cache_read),
            format_tokens(self.cache_write),
            format_tokens(used),
            format_tokens(used),
            format_tokens(window),
            percent,
            pricing,
        )
    }

    fn render_input_meta(&self, frame: &mut Frame, input_area: Rect) {
        if input_area.width < 4 || input_area.height == 0 {
            return;
        }
        let meta = Rect {
            x: input_area.x.saturating_add(1),
            y: input_area.y.saturating_add(input_area.height),
            width: input_area.width.saturating_sub(2),
            height: 2,
        };
        if meta.y >= frame.area().bottom() {
            return;
        }
        let mode = if self.chat_insert { "INSERT" } else { "NORMAL" };
        let identity = format!(
            "{} · {} · {}/{}",
            mode, self.mode, self.provider, self.model
        );
        let used = self.tokens_in.saturating_add(self.tokens_out);
        let window = crate::token::context_window_with_override(
            &self.provider,
            &self.model,
            self.config.general.context_window,
        );
        let percent = used
            .saturating_mul(100)
            .checked_div(window)
            .unwrap_or(0)
            .min(100);
        let cost = self.estimated_cost();
        let mut tokens = format!(
            "{} / {} tok ({}%)  ·  ${cost:.4}  ·  Ctrl+K commands",
            format_tokens(used),
            format_tokens(window),
            percent
        );
        if let Some(line) = &self.status_line {
            tokens = format!("{line}  ·  {tokens}");
        }
        frame.render_widget(
            Paragraph::new(Text::from(vec![
                Line::from(Span::styled(identity, self.theme.dim())),
                Line::from(Span::styled(tokens, self.theme.dim())),
            ])),
            meta,
        );
    }

    fn input_height(&self, width: usize) -> u16 {
        let (lines, _, _) = self.input_layout(width.max(1));
        (lines.len() as u16 + 2).clamp(3, 14)
    }

    fn input_layout(&self, width: usize) -> (Vec<String>, usize, usize) {
        let width = width.max(1);
        let (logical_line, logical_col) = self.input.cursor_position();
        let mut visual = Vec::new();
        let mut cursor = (0usize, 0usize);
        for (index, line) in self.input.lines().iter().enumerate() {
            let chunks = wrap_input_line(line, width);
            if index == logical_line {
                let mut line_index = logical_col / width;
                let mut column = logical_col % width;
                if logical_col > 0 && column == 0 {
                    line_index = line_index.saturating_sub(1);
                    column = width.saturating_sub(1);
                }
                let line_index = line_index.min(chunks.len().saturating_sub(1));
                cursor = (
                    visual.len() + line_index,
                    column.min(width.saturating_sub(1)),
                );
            }
            visual.extend(chunks);
        }
        if visual.is_empty() {
            visual.push(String::new());
        }
        (visual, cursor.0, cursor.1)
    }

    fn render_input(&mut self, frame: &mut Frame, area: Rect, focused: bool, placeholder: &str) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if focused {
                self.theme.palette.border_focus
            } else {
                self.theme.palette.border
            }))
            .style(Style::default().bg(self.theme.palette.input_bg))
            .title(Span::styled(
                " Message ",
                Style::default().fg(if focused {
                    self.theme.palette.accent
                } else {
                    self.theme.palette.dim
                }),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let width = inner.width.saturating_sub(1).max(1) as usize;
        let (lines, cursor_line, cursor_col) = self.input_layout(width);
        if self.input.is_empty() {
            let placeholder = if self.chat_insert {
                placeholder
            } else {
                "i or Enter to type · Ctrl+K for commands"
            };
            frame.render_widget(
                Paragraph::new(truncate_chars(placeholder, inner.width as usize))
                    .style(self.theme.dim()),
                inner,
            );
            if focused && self.chat_insert {
                frame.set_cursor_position(Position::new(inner.x, inner.y));
            }
        } else {
            let height = inner.height as usize;
            let start = cursor_line.saturating_sub(height.saturating_sub(1));
            let visible: Vec<Line> = lines
                .iter()
                .skip(start)
                .take(height)
                .map(|line| Line::from(Span::styled(line.clone(), self.theme.text())))
                .collect();
            frame.render_widget(Paragraph::new(Text::from(visible)), inner);
            if focused && self.chat_insert {
                let x = inner.x + cursor_col.min(width.saturating_sub(1)) as u16;
                let y = inner.y + cursor_line.saturating_sub(start) as u16;
                frame.set_cursor_position(Position::new(
                    x.min(inner.right().saturating_sub(1)),
                    y.min(inner.bottom().saturating_sub(1)),
                ));
            }
        }
    }

    fn render_plan(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Plan;
        let inner = pane(frame, area, "Plan", focused, &self.theme);
        let sections = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
        let lines = self.plan.build_lines(sections[0].width.max(1), &self.theme);
        self.plan.viewport_height = sections[0].height;
        self.plan.ensure_cursor_visible(sections[0].height);
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .style(self.theme.text())
                .scroll((self.plan.scroll, 0)),
            sections[0],
        );
        frame.render_widget(
            Paragraph::new(self.plan.hint(&self.theme)).style(self.theme.dim()),
            sections[1],
        );
    }

    fn render_todos(&mut self, frame: &mut Frame, area: Rect) {
        let inner = pane(frame, area, "Todos", false, &self.theme);
        let todos = self
            .ctx
            .todos
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let lines = if todos.is_empty() {
            vec![Line::from(Span::styled(
                "No todos yet. Ask the agent to plan multi-step work.",
                self.theme.dim(),
            ))]
        } else {
            let done = todos
                .iter()
                .filter(|todo| todo.status == "completed")
                .count();
            let mut lines = vec![Line::from(Span::styled(
                format!("{done}/{} done", todos.len()),
                self.theme.dim(),
            ))];
            for todo in &todos {
                let color = match todo.status.as_str() {
                    "completed" => self.theme.palette.success,
                    "in_progress" => self.theme.palette.accent,
                    _ => self.theme.palette.dim,
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        "{} {}",
                        todo.marker(),
                        truncate_chars(&todo.content, inner.width.saturating_sub(6) as usize)
                    ),
                    Style::default().fg(color),
                )));
            }
            lines
        };
        frame.render_widget(Paragraph::new(Text::from(lines)), inner);
    }

    fn render_diff(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Diff;
        let title = match self.diff.mode {
            crate::ui::diff::DiffMode::Unified => "Diff · unified · c: chat",
            crate::ui::diff::DiffMode::Split => "Diff · split · c: chat",
        };
        let inner = pane(frame, area, title, focused, &self.theme);
        let sections = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
        let lines = self
            .diff
            .build_lines(sections[0].width.max(1), &self.theme, &self.syntax);
        self.diff.viewport_height = sections[0].height;
        self.diff.ensure_hunk_visible(sections[0].height);
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .style(self.theme.text())
                .scroll((self.diff.scroll, 0)),
            sections[0],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                self.diff.hint(sections[1].width as usize),
                self.theme.dim(),
            ))),
            sections[1],
        );
    }

    fn render_agents(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Agents;
        let inner = pane(frame, area, "Agents", focused, &self.theme);
        let sections = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
        let lines = self
            .agents
            .build_lines(sections[0].width.max(1), &self.theme);
        self.agents.viewport_height = sections[0].height;
        self.agents.ensure_cursor_visible(sections[0].height);
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .style(self.theme.text())
                .scroll((self.agents.scroll, 0)),
            sections[0],
        );
        frame.render_widget(
            Paragraph::new(self.agents.hint(&self.theme)).style(self.theme.dim()),
            sections[1],
        );
    }

    fn render_status(&mut self, frame: &mut Frame, area: Rect) {
        let palette = self.theme.palette;
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.status_bg)),
            area,
        );

        let focus = if self.focus == Focus::Chat {
            if self.chat_insert {
                "CHAT·INSERT"
            } else {
                "CHAT"
            }
        } else {
            match self.focus {
                Focus::Sessions => "SESSIONS",
                Focus::Plan => "PLAN",
                Focus::Diff => "DIFF",
                Focus::Agents => "AGENTS",
                Focus::Chat => "CHAT",
            }
        };

        let mut spans = vec![Span::styled(
            format!(" {focus} "),
            Style::default()
                .bg(palette.accent)
                .fg(palette.bg)
                .add_modifier(Modifier::BOLD),
        )];
        spans.push(Span::styled(
            format!("· {} ", truncate_chars(&self.current_session_title(), 28)),
            Style::default().fg(palette.dim),
        ));

        if let Some(plan) = &self.plan.plan {
            let done = plan
                .steps
                .iter()
                .filter(|step| step.status == crate::agent::plan::StepStatus::Done)
                .count();
            spans.push(Span::styled(
                format!("· plan {done}/{} ", plan.steps.len()),
                Style::default().fg(palette.dim),
            ));
        }
        if let Ok(todos) = self.ctx.todos.lock()
            && !todos.is_empty()
        {
            let done = todos
                .iter()
                .filter(|todo| todo.status == "completed")
                .count();
            spans.push(Span::styled(
                format!("· todos {done}/{} ", todos.len()),
                Style::default().fg(palette.dim),
            ));
        }

        if self.approval.is_some() {
            spans.push(Span::styled(
                " APPROVAL REQUIRED ",
                Style::default().bg(palette.error).fg(palette.bg),
            ));
        } else if self.busy {
            spans.push(Span::styled(
                format!("{} ", spinner(self.spinner)),
                Style::default().fg(palette.accent),
            ));
            if let Some(started) = self.turn_started {
                spans.push(Span::styled(
                    format!("{}s ", started.elapsed().as_secs()),
                    Style::default().fg(palette.dim),
                ));
            }
        }

        let (message, message_color) = if let Some(toast) = &self.toast {
            (toast.text.clone(), toast.color)
        } else {
            (self.status_text.clone(), palette.dim)
        };
        spans.push(Span::styled(message, Style::default().fg(message_color)));
        spans.push(Span::styled(
            "  · Ctrl+K palette · F2 settings · ? help ",
            Style::default().fg(palette.dim),
        ));
        spans.push(Span::styled(
            format!(
                "· {} ",
                truncate_chars(&self.ctx.cwd.display().to_string(), 28)
            ),
            Style::default().fg(palette.dim),
        ));

        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(palette.status_bg)),
            area,
        );
    }

    fn render_info(&self, frame: &mut Frame, title: &str, text: &str, scroll: u16) {
        let popup = popup_rect(frame.area(), 75, 80);
        let inner = popup_block(frame, popup, title, &self.theme);
        let paragraph = Paragraph::new(text.to_string())
            .style(self.theme.text())
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false });
        frame.render_widget(paragraph, inner);
    }

    fn render_help(&self, frame: &mut Frame) {
        let popup = popup_rect(frame.area(), 75, 80);
        let inner = popup_block(frame, popup, "Help", &self.theme);
        let credentials_path = credentials::path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "credentials.toml".to_string());
        let sandbox = self
            .ctx
            .sandbox_root
            .as_ref()
            .map(|root| root.display().to_string())
            .unwrap_or_else(|| "(disabled)".to_string());
        let db_path = self
            .store
            .as_ref()
            .map(|store| store.path().display().to_string())
            .unwrap_or_else(|| "(disabled)".to_string());
        let theme_name = self.theme.name;
        let config_hint = format!(
            "config: {}  ·  db: {}  ·  theme: {}  ·  sandbox: {}  ·  credentials: {}",
            self.config_path.display(),
            db_path,
            theme_name,
            sandbox,
            credentials_path
        );
        let text = vec![
            help_line(
                "Global",
                "Ctrl+K palette · Ctrl+B sidebar · Ctrl+E rail · F1 help · F2 settings · Ctrl+C quit",
                &self.theme,
            ),
            help_line(
                "Chat",
                "Esc normal · i/Enter insert · Enter send · j/k scroll · g/G top/bottom · z thinking",
                &self.theme,
            ),
            help_line(
                "Sessions",
                "s list · n new · Enter switch · d delete · durable resume",
                &self.theme,
            ),
            help_line(
                "Tasks",
                "T list persisted plan tasks · Enter jump to step",
                &self.theme,
            ),
            help_line(
                "Plan",
                "j/k select · space approve · a/n all/none · e edit · r reorder · d delete · Enter execute",
                &self.theme,
            ),
            help_line(
                "Diff",
                "j/k hunk · h/l file · a/A accept hunk/file · r/R reject · u unified/split · ←/→ scroll",
                &self.theme,
            ),
            help_line(
                "Agents",
                "j/k select · live read-only subagent status",
                &self.theme,
            ),
            help_line(
                "Chat commands",
                "/plan · /mode · /effort · /cost · /todos · /fork · /share · /undo · /redo · /rewind · /init · /memory merge|dismiss · /context · /permissions · /hooks · /commands · /skills · /agents · /processes · /reload · # note · /help",
                &self.theme,
            ),
            help_line(
                "Settings",
                "F2 OpenCode API key · stored in credentials.toml with mode 0600",
                &self.theme,
            ),
            help_line("Config", &config_hint, &self.theme),
            Line::from(""),
            Line::from(Span::styled(
                "Mouse: click to focus panes; wheel scrolls chat / plan / diff / agents.",
                self.theme.dim(),
            )),
            Line::from(Span::styled("Esc or ? closes this help.", self.theme.dim())),
        ];
        frame.render_widget(
            Paragraph::new(Text::from(text))
                .style(self.theme.text())
                .wrap(Wrap { trim: false }),
            inner,
        );
    }

    fn render_mentions(&self, frame: &mut Frame, state: &MentionState) {
        let popup = popup_rect(frame.area(), 60, 40);
        let inner = popup_block(frame, popup, "Files", &self.theme);
        let sections = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("@", Style::default().fg(self.theme.palette.accent)),
                Span::styled(state.query.clone(), self.theme.text()),
            ])),
            sections[0],
        );
        let lines: Vec<Line> = state
            .matches
            .iter()
            .enumerate()
            .take(sections[1].height as usize)
            .map(|(index, path)| {
                let style = if index == state.selected {
                    Style::default()
                        .bg(self.theme.palette.selection_bg)
                        .fg(self.theme.palette.fg)
                } else {
                    self.theme.text()
                };
                Line::from(Span::styled(format!("  {path}"), style))
            })
            .collect();
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[1]);
    }

    fn render_commands(&self, frame: &mut Frame, state: &CommandState) {
        let popup = popup_rect(frame.area(), 64, 50);
        let inner = popup_block(frame, popup, "Commands & skills", &self.theme);
        let sections = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("/", Style::default().fg(self.theme.palette.accent)),
                Span::styled(state.query.clone(), self.theme.text()),
                Span::styled(
                    "  (↑/↓ select · Enter insert · Esc close)",
                    self.theme.dim(),
                ),
            ])),
            sections[0],
        );
        if state.entries.is_empty() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "No matching commands or skills.",
                    self.theme.dim(),
                ))),
                sections[1],
            );
            return;
        }
        let height = sections[1].height as usize;
        let offset = state.selected.saturating_sub(height.saturating_sub(1));
        let lines: Vec<Line> = state
            .entries
            .iter()
            .enumerate()
            .skip(offset)
            .take(height)
            .map(|(index, entry)| {
                let style = if index == state.selected {
                    Style::default()
                        .bg(self.theme.palette.selection_bg)
                        .fg(self.theme.palette.fg)
                } else {
                    self.theme.text()
                };
                Line::from(vec![
                    Span::styled(
                        format!("  {:<18}", truncate_chars(&entry.insert, 18)),
                        style.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        truncate_chars(
                            &entry.description,
                            sections[1].width.saturating_sub(22) as usize,
                        ),
                        if index == state.selected {
                            style
                        } else {
                            self.theme.dim()
                        },
                    ),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[1]);
    }

    fn render_palette(&self, frame: &mut Frame, state: &PaletteState) {
        let popup = popup_rect(frame.area(), 62, 66);
        let inner = popup_block(frame, popup, "Command palette", &self.theme);
        let sections = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

        let query = state.input.value();
        let (visible, cursor_col) = state
            .input
            .window(sections[0].width.saturating_sub(3) as usize);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("> ", Style::default().fg(self.theme.palette.accent)),
                Span::styled(
                    if visible.is_empty() {
                        "type to filter…".to_string()
                    } else {
                        visible
                    },
                    if state.input.is_empty() {
                        self.theme.dim()
                    } else {
                        self.theme.text()
                    },
                ),
            ])),
            sections[0],
        );
        frame.set_cursor_position(Position::new(
            (sections[0].x + 2 + cursor_col as u16).min(sections[0].right().saturating_sub(1)),
            sections[0].y,
        ));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(sections[1].width as usize),
                self.theme.dim(),
            ))),
            sections[1],
        );

        let actions = self.filtered_actions(&query);
        let height = sections[2].height as usize;
        let offset = state.selected.saturating_sub(height.saturating_sub(1));
        let lines: Vec<Line> = actions
            .iter()
            .enumerate()
            .skip(offset)
            .take(height)
            .map(|(index, action)| {
                let style = if index == state.selected {
                    Style::default()
                        .bg(self.theme.palette.selection_bg)
                        .fg(self.theme.palette.fg)
                } else {
                    self.theme.text()
                };
                Line::from(vec![
                    Span::styled(format!("  {:<36}", action.label()), style),
                    Span::styled(action.hint().to_string(), self.theme.dim()),
                ])
            })
            .collect();
        let lines = if lines.is_empty() {
            vec![Line::from(Span::styled("  no matches", self.theme.dim()))]
        } else {
            lines
        };
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[2]);
    }

    fn render_models(&self, frame: &mut Frame, picker: &ModelPicker) {
        let popup = popup_rect(frame.area(), 64, 70);
        let inner = popup_block(frame, popup, "Models · all providers", &self.theme);
        let sections = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

        let (visible, cursor_col) = picker
            .input
            .window(sections[0].width.saturating_sub(3) as usize);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("> ", Style::default().fg(self.theme.palette.accent)),
                Span::styled(
                    if visible.is_empty() {
                        "filter models…".to_string()
                    } else {
                        visible
                    },
                    if picker.input.is_empty() {
                        self.theme.dim()
                    } else {
                        self.theme.text()
                    },
                ),
            ])),
            sections[0],
        );
        frame.set_cursor_position(Position::new(
            (sections[0].x + 2 + cursor_col as u16).min(sections[0].right().saturating_sub(1)),
            sections[0].y,
        ));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(sections[1].width as usize),
                self.theme.dim(),
            ))),
            sections[1],
        );

        let models = filtered_models(picker);
        let height = sections[2].height as usize;
        let offset = picker.selected.saturating_sub(height.saturating_sub(1));
        let mut lines: Vec<Line> = Vec::new();
        if picker.loading {
            lines.push(Line::from(Span::styled(
                "  loading models…",
                self.theme.dim(),
            )));
        } else if models.is_empty() {
            lines.push(Line::from(Span::styled(
                "  no models found",
                self.theme.dim(),
            )));
        } else {
            for (index, choice) in models.iter().enumerate().skip(offset).take(height) {
                let selected = index == picker.selected;
                let style = if selected {
                    Style::default()
                        .bg(self.theme.palette.selection_bg)
                        .fg(self.theme.palette.fg)
                } else {
                    self.theme.text()
                };
                let marker = if choice.current {
                    " * "
                } else if choice.needs_key {
                    " ! "
                } else {
                    "   "
                };
                lines.push(Line::from(vec![
                    Span::styled(marker, style.fg(self.theme.palette.success)),
                    Span::styled(format!("{}/{}", choice.provider, choice.model), style),
                ]));
            }
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[2]);

        let footer = picker.errors.first().cloned().unwrap_or_else(|| {
            format!(
                "current: {}/{} · Enter switch · Esc close · ! = key required",
                picker.current_provider, picker.current_model
            )
        });
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_chars(&footer, sections[3].width as usize),
                if picker.errors.is_empty() {
                    self.theme.dim()
                } else {
                    Style::default().fg(self.theme.palette.warning)
                },
            ))),
            sections[3],
        );
    }

    fn render_tools(&self, frame: &mut Frame, state: &ToolsOverlay) {
        let popup = popup_rect(frame.area(), 86, 76);
        let inner = popup_block(frame, popup, "Tool log", &self.theme);
        let mut lines: Vec<Line> = Vec::new();
        let mut selected_line = 0usize;

        if self.tools.is_empty() {
            lines.push(Line::from(Span::styled(
                "No tool calls yet.",
                self.theme.dim(),
            )));
        }
        for (index, tool) in self.tools.iter().enumerate() {
            let selected = index == state.selected;
            if selected {
                selected_line = lines.len();
            }
            let (icon, color) = if tool.output.is_empty() {
                ("▸", self.theme.palette.tool)
            } else if tool.is_error {
                ("✗", self.theme.palette.error)
            } else {
                ("✓", self.theme.palette.success)
            };
            let duration = tool
                .duration_ms
                .map(|ms| format!(" ({ms} ms)"))
                .unwrap_or_default();
            let style = if selected {
                Style::default().bg(self.theme.palette.selection_bg)
            } else {
                Style::default()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{icon} "), style.fg(color)),
                Span::styled(
                    format!("{}{duration}", tool.name),
                    style.fg(self.theme.palette.fg),
                ),
                Span::styled(
                    format!("  {}", one_line(&tool.arguments, 120)),
                    style.fg(self.theme.palette.dim),
                ),
            ]));
            if selected || tool.expanded {
                let output = if tool.output.is_empty() {
                    "running…"
                } else {
                    &tool.output
                };
                for line in output
                    .lines()
                    .take(if tool.expanded { usize::MAX } else { 24 })
                {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  {}",
                            truncate_chars(line, inner.width.saturating_sub(4) as usize)
                        ),
                        Style::default().fg(if tool.is_error {
                            self.theme.palette.error
                        } else {
                            self.theme.palette.dim
                        }),
                    )));
                }
                lines.push(Line::from(""));
            }
        }

        let height = inner.height as usize;
        let offset = selected_line.saturating_sub(height.saturating_sub(1));
        frame.render_widget(
            Paragraph::new(Text::from(lines)).scroll((offset.min(u16::MAX as usize) as u16, 0)),
            inner,
        );
    }

    fn render_plan_edit(&self, frame: &mut Frame, state: &PlanEditState) {
        let popup = popup_rect(frame.area(), 70, 26);
        let title = format!("Edit step {}", state.index + 1);
        let inner = popup_block(frame, popup, &title, &self.theme);
        let sections = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);
        let (visible, cursor_col) = state
            .input
            .window(sections[0].width.saturating_sub(1) as usize);
        frame.render_widget(
            Paragraph::new(visible).style(self.theme.text()),
            sections[0],
        );
        frame.set_cursor_position(Position::new(
            (sections[0].x + cursor_col as u16).min(sections[0].right().saturating_sub(1)),
            sections[0].y,
        ));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Enter save · Esc cancel",
                self.theme.dim(),
            ))),
            sections[2],
        );
    }

    fn render_settings(&self, frame: &mut Frame, state: &SettingsState) {
        let popup = popup_rect(frame.area(), 76, 44);
        let inner = popup_block(frame, popup, "Settings", &self.theme);
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "OpenCode API key",
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD),
            ))),
            rows[0],
        );

        let path = credentials::path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "credentials.toml".to_string());
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_chars(
                    &format!("Stored at: {path} (mode 0600, outside config.toml)"),
                    rows[1].width as usize,
                ),
                self.theme.dim(),
            ))),
            rows[1],
        );

        let env_set = std::env::var("OPENCODE_API_KEY")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                if env_set {
                    "OPENCODE_API_KEY is set and takes precedence over the stored key."
                } else {
                    "Paste a key below and press Enter. It is never shown in config output."
                },
                self.theme.dim(),
            ))),
            rows[2],
        );

        if let Some((status, color)) = &state.status {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_chars(status, rows[3].width as usize),
                    Style::default().fg(*color),
                ))),
                rows[3],
            );
        }

        let (visible, cursor_col) = state.input.window(rows[5].width.saturating_sub(5) as usize);
        let masked = "•".repeat(visible.chars().count());
        let mut spans = vec![Span::styled("Key: ", self.theme.dim())];
        if masked.is_empty() {
            spans.push(Span::styled("paste or type an API key…", self.theme.dim()));
        } else {
            spans.push(Span::styled(masked, self.theme.text()));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), rows[5]);
        frame.set_cursor_position(Position::new(
            (rows[5].x + 5 + cursor_col as u16).min(rows[5].right().saturating_sub(1)),
            rows[5].y,
        ));

        frame.render_widget(
            Paragraph::new(Text::from(vec![
                Line::from(Span::styled(
                    "Enter save · Esc cancel · Ctrl+D remove stored key",
                    self.theme.dim(),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "After saving, use Ctrl+K → “Switch provider: opencode”.",
                    self.theme.dim(),
                )),
            ])),
            rows[6],
        );
    }

    fn render_tasks(&self, frame: &mut Frame, state: &TaskListState) {
        let popup = popup_rect(frame.area(), 72, 64);
        let inner = popup_block(frame, popup, "Tasks", &self.theme);
        let sections = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
        let height = sections[0].height as usize;
        let offset = state.selected.saturating_sub(height.saturating_sub(1));
        let mut lines = Vec::new();
        for (index, task) in state.tasks.iter().enumerate().skip(offset).take(height) {
            let selected = index == state.selected;
            let style = if selected {
                Style::default()
                    .bg(self.theme.palette.selection_bg)
                    .fg(self.theme.palette.fg)
            } else {
                self.theme.text()
            };
            let icon = match task.status.as_str() {
                "done" => "✓",
                "failed" => "✗",
                "running" => "▸",
                "skipped" => "-",
                _ => "·",
            };
            let deps = if task.depends_on.is_empty() {
                String::new()
            } else {
                format!("  ({} deps)", task.depends_on.len())
            };
            lines.push(Line::from(Span::styled(
                format!(
                    " {icon} {:>2}. {}{deps}",
                    task.index + 1,
                    truncate_chars(&task.title, sections[0].width.saturating_sub(12) as usize)
                ),
                style,
            )));
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled("No tasks", self.theme.dim())));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[0]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Enter jump to task · j/k select · Esc close",
                self.theme.dim(),
            ))),
            sections[1],
        );
    }

    fn render_approval(&self, frame: &mut Frame) {
        let Some(approval) = &self.approval else {
            return;
        };
        let popup = popup_rect(frame.area(), 72, 56);
        let inner = popup_block(frame, popup, "Approval required", &self.theme);
        let request = &approval.request;

        let mut lines = vec![
            Line::from(vec![
                Span::styled("tool: ", self.theme.dim()),
                Span::styled(
                    request.tool.clone(),
                    Style::default()
                        .fg(self.theme.palette.accent)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("subject: ", self.theme.dim()),
                Span::styled(
                    request.subject.clone(),
                    Style::default().fg(self.theme.palette.fg),
                ),
            ]),
            Line::from(vec![
                Span::styled("reason: ", self.theme.dim()),
                Span::styled(
                    request.reason.clone(),
                    Style::default().fg(self.theme.palette.warning),
                ),
            ]),
        ];
        if let Some(step) = request.plan_step {
            lines.push(Line::from(vec![
                Span::styled("plan step: ", self.theme.dim()),
                Span::styled(step.to_string(), self.theme.text()),
            ]));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("arguments:", self.theme.dim())));
        let pretty = serde_json::to_string_pretty(&request.arguments)
            .unwrap_or_else(|_| request.arguments.to_string());
        for line in pretty.lines().take(40) {
            lines.push(Line::from(Span::styled(
                format!(
                    "  {}",
                    slice_chars(line, 0, inner.width.saturating_sub(4) as usize)
                ),
                self.theme.text(),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                "y",
                Style::default()
                    .fg(self.theme.palette.success)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" allow once   ", self.theme.text()),
            Span::styled(
                "a",
                Style::default()
                    .fg(self.theme.palette.success)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" always this tool   ", self.theme.text()),
            Span::styled(
                "p",
                Style::default()
                    .fg(self.theme.palette.success)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" save project rule   ", self.theme.text()),
            Span::styled(
                "n",
                Style::default()
                    .fg(self.theme.palette.error)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" deny   ", self.theme.text()),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(self.theme.palette.error)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" deny", self.theme.text()),
        ]));

        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .style(self.theme.text())
                .scroll((approval.scroll, 0)),
            inner,
        );
    }

    fn render_question(&self, frame: &mut Frame) {
        let Some(modal) = &self.question else {
            return;
        };
        let popup = popup_rect(frame.area(), 72, 55);
        let inner = popup_block(frame, popup, "Agent question", &self.theme);

        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(vec![
            Span::styled("ask_user: ", self.theme.dim()),
            Span::styled(
                modal.request.question.clone(),
                Style::default().fg(self.theme.palette.accent),
            ),
        ]));
        if !modal.request.choices.is_empty() {
            lines.push(Line::from(""));
            for (index, choice) in modal.request.choices.iter().enumerate() {
                let selected = index == modal.selected;
                let marker = if selected { "❯" } else { " " };
                let number = index + 1;
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {marker} {number}. "),
                        if selected {
                            Style::default()
                                .fg(self.theme.palette.accent)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            self.theme.dim()
                        },
                    ),
                    Span::styled(choice.clone(), self.theme.text()),
                ]));
            }
        }
        let width = inner.width.saturating_sub(6) as usize;
        if modal.request.allow_free_text {
            lines.push(Line::from(""));
            let value = modal.input.value();
            let visible = slice_chars(&value, value.chars().count().saturating_sub(width), width);
            lines.push(Line::from(vec![
                Span::styled("your answer: ", self.theme.dim()),
                Span::styled(
                    format!("{visible}▏"),
                    Style::default().fg(self.theme.palette.fg),
                ),
            ]));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                "↑/↓",
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" select   ", self.theme.text()),
            Span::styled(
                "1-8",
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" quick pick   ", self.theme.text()),
            Span::styled(
                "type + Enter",
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" custom   ", self.theme.text()),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(self.theme.palette.error)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" skip (agent proceeds)", self.theme.text()),
        ]));

        frame.render_widget(
            Paragraph::new(Text::from(lines)).style(self.theme.text()),
            inner,
        );
    }
}

fn pane(frame: &mut Frame, area: Rect, title: &str, focused: bool, theme: &Theme) -> Rect {
    let border = if focused {
        theme.palette.border_focus
    } else {
        theme.palette.border
    };
    let title_color = if focused {
        theme.palette.accent
    } else {
        theme.palette.dim
    };
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(border))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(title_color),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn popup_block(frame: &mut Frame, popup: Rect, title: &str, theme: &Theme) -> Rect {
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.palette.border_focus))
        .style(Style::default().bg(theme.palette.bg))
        .title(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(theme.palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    inner
}

fn help_line<'a>(section: &'a str, text: &'a str, theme: &Theme) -> Line<'a> {
    Line::from(vec![
        Span::styled(
            format!("{section:<13}"),
            Style::default()
                .fg(theme.palette.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(text, theme.text()),
    ])
}

fn filtered_models(picker: &ModelPicker) -> Vec<ModelChoice> {
    let query = picker.input.value().to_ascii_lowercase();
    picker
        .entries
        .iter()
        .filter(|choice| {
            query.is_empty()
                || format!("{}/{}", choice.provider, choice.model)
                    .to_ascii_lowercase()
                    .contains(&query)
        })
        .cloned()
        .collect()
}

fn filter_mentions(files: &[String], query: &str) -> Vec<String> {
    let query = query.to_ascii_lowercase();
    let mut matches: Vec<(i32, &String)> = files
        .iter()
        .filter_map(|file| {
            let lower = file.to_ascii_lowercase();
            let score = if query.is_empty() {
                Some(0)
            } else if lower.ends_with(&query) {
                Some(3)
            } else if lower.contains(&query) {
                Some(2)
            } else {
                fuzzy_score(&lower, &query)
            }?;
            Some((score + if lower.len() < 60 { 1 } else { 0 }, file))
        })
        .collect();
    matches.sort_by_key(|(score, file)| (std::cmp::Reverse(*score), file.len()));
    matches
        .into_iter()
        .take(50)
        .map(|(_, file)| file.clone())
        .collect()
}

fn mention_index(cwd: &std::path::Path) -> Vec<String> {
    let mut files = Vec::new();
    let walker = ignore::WalkBuilder::new(cwd)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .max_depth(Some(8))
        .build();
    for entry in walker.flatten() {
        if files.len() >= 5_000 {
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.components().any(|component| {
            matches!(
                component,
                std::path::Component::Normal(name)
                    if name == ".git" || name == "target" || name == "node_modules"
            )
        }) {
            continue;
        }
        if let Ok(relative) = path.strip_prefix(cwd) {
            files.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    files.sort();
    files
}

fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut score = 0;
    let mut position = 0;
    for ch in needle.chars() {
        let index = haystack[position..].find(ch)?;
        score += if index == 0 { 4 } else { 1 };
        position += index + ch.len_utf8();
    }
    Some(score)
}

fn marquee_text(text: &str, tick: usize, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(text) <= width {
        return truncate_chars(text, width);
    }
    let loop_text = format!("{text}   ·   ");
    let chars: Vec<char> = loop_text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let offset = tick % chars.len();
    let mut visible = String::new();
    let mut used = 0usize;
    for index in 0..chars.len() {
        let ch = chars[(offset + index) % chars.len()];
        let cell_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cell_width > width {
            break;
        }
        visible.push(ch);
        used += cell_width;
    }
    visible
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChromeVisibility {
    sidebar: bool,
    rail: bool,
}

/// Decide which side panes fit at the current terminal width.
fn chrome_visibility(width: u16, show_sidebar: bool, show_rail: bool) -> ChromeVisibility {
    ChromeVisibility {
        sidebar: show_sidebar && width >= 90,
        rail: show_rail && width >= 100,
    }
}

fn rect_contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

fn wrap_input_line(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if line.is_empty() {
        return vec![String::new()];
    }
    let chars: Vec<char> = line.chars().collect();
    chars
        .chunks(width)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

fn builtin_slash_commands() -> Vec<(&'static str, &'static str, bool)> {
    vec![
        ("plan", "Create an editable plan, then execute it", true),
        ("init", "Analyze the repo and write PALICODE.md", false),
        ("memory", "Show, merge, or dismiss project memory", false),
        ("context", "Show the context-window meter", false),
        ("cost", "Show token usage and estimated cost", false),
        ("todos", "Show the session todo list", false),
        ("fork", "Fork the current session", false),
        ("share", "Export the session as Markdown or JSON", false),
        ("undo", "Undo file changes from recent turns", false),
        ("redo", "Redo the last undone turn", false),
        ("rewind", "Restore files from the last turn", false),
        ("mode", "Show or set the approval mode", true),
        ("effort", "Show or set reasoning effort (or default)", true),
        ("model", "Switch model", false),
        ("provider", "List or switch provider", true),
        ("permissions", "Show effective permission rules", false),
        ("theme", "List or set a theme", true),
        ("tools", "List available tools", false),
        ("system", "Show or replace the system prompt", true),
        ("clear", "Clear conversation history", false),
        ("history", "Show message count", false),
        ("cwd", "Show the workspace directory", false),
        ("copy", "Copy the transcript with OSC 52", false),
        ("export", "Write the transcript to a file", true),
        ("search", "Search the transcript", true),
        ("help", "Show keybindings and commands", false),
        ("quit", "Exit palicode", false),
    ]
}

fn parse_memory_ids<'a>(parts: impl Iterator<Item = &'a str>) -> Option<Vec<i64>> {
    let mut ids = Vec::new();
    for part in parts {
        if part == "all" {
            return None;
        }
        if let Ok(id) = part.trim_matches(',').parse::<i64>() {
            ids.push(id);
        }
    }
    if ids.is_empty() { None } else { Some(ids) }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::plan::{Plan, PlanStep, Risk, StepStatus};
    use crate::ui::chat::ChatItem;
    use ratatui::backend::TestBackend;
    use tempfile::tempdir;
    use tokio::sync::mpsc;

    fn test_app(root: &std::path::Path) -> (App, mpsc::UnboundedReceiver<AgentCommand>) {
        let config = Config::default();
        let ctx = ToolContext::from_config(root, &config.tools).unwrap();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (_ui_tx, ui_rx) = mpsc::unbounded_channel();
        let app = App::new(
            config,
            root.join("config.toml"),
            ctx,
            "ollama".to_string(),
            "qwen3.5:9b".to_string(),
            None,
            Bootstrap::default(),
            command_tx,
            ui_rx,
        );
        (app, command_rx)
    }

    #[test]
    fn effort_command_sets_the_session_level() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.input.set("/effort high");
        app.submit_input();
        assert_eq!(app.effort.as_deref(), Some("high"));
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentCommand::SetEffort(Some(level))) if level == "high"
        ));

        app.input.set("/effort default");
        app.submit_input();
        assert!(app.effort.is_none());
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::SetEffort(None))));
    }

    #[test]
    fn responsive_chrome_hides_panes_that_do_not_fit() {
        assert_eq!(
            chrome_visibility(80, true, true),
            ChromeVisibility {
                sidebar: false,
                rail: false
            }
        );
        assert_eq!(
            chrome_visibility(95, true, true),
            ChromeVisibility {
                sidebar: true,
                rail: false
            }
        );
        assert_eq!(
            chrome_visibility(120, true, true),
            ChromeVisibility {
                sidebar: true,
                rail: true
            }
        );
        assert_eq!(
            chrome_visibility(120, false, false),
            ChromeVisibility {
                sidebar: false,
                rail: false
            }
        );
    }

    #[test]
    fn renders_at_eighty_columns_and_at_sixty_sixteen() {
        for (width, height) in [(80, 24), (60, 16)] {
            let dir = tempdir().unwrap();
            let (mut app, _rx) = test_app(dir.path());
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            assert!(app.layout.chat.width > 0);
            assert_eq!(app.layout.sessions, Rect::default());
        }
    }

    #[test]
    fn marquee_respects_display_width_for_wide_characters() {
        let rendered = marquee_text("你好世界你好世界", 3, 7);
        assert!(display_width(&rendered) <= 7);
    }

    #[test]
    fn renders_todos_in_rail() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.ctx
            .todos
            .lock()
            .unwrap()
            .push(crate::tools::todo::TodoItem {
                content: "write the fix".to_string(),
                status: "in_progress".to_string(),
                active_form: Some("writing the fix".to_string()),
            });
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.layout.todos.height > 0);
        assert!(app.layout.agents.height > 0);
    }

    #[test]
    fn renders_all_panes() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();

        let mut plan = Plan {
            title: "Test plan".to_string(),
            goal: "Do the task".to_string(),
            steps: vec![PlanStep {
                description: "First step".to_string(),
                files: vec!["src/main.rs".to_string()],
                risk: Risk::Low,
                status: StepStatus::Pending,
            }],
            notes: None,
        };
        app.on_bus_event(Event::Plan(plan.clone()));
        plan.steps[0].status = StepStatus::Done;
        app.on_bus_event(Event::Plan(plan));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.plan.review || !app.plan.running);
    }

    #[test]
    fn tasks_overlay_lists_persisted_plan_tasks() {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let now = now_epoch();
        store
            .insert_session(&SessionRecord {
                id: "default".to_string(),
                title: "Task session".to_string(),
                provider: "ollama".to_string(),
                model: "qwen3.5:9b".to_string(),
                cwd: dir.path().display().to_string(),
                status: SESSION_ACTIVE.to_string(),
                turns: 0,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let plan = Plan {
            title: "Task plan".to_string(),
            goal: "Do tasks".to_string(),
            steps: vec![
                PlanStep {
                    description: "First task".to_string(),
                    files: Vec::new(),
                    risk: Risk::Low,
                    status: StepStatus::Pending,
                },
                PlanStep {
                    description: "Second task".to_string(),
                    files: Vec::new(),
                    risk: Risk::Medium,
                    status: StepStatus::Pending,
                },
            ],
            notes: None,
        };
        store.save_plan("default", &plan).unwrap();

        let config = Config::default();
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let bootstrap = Bootstrap {
            session_id: "default".to_string(),
            sessions: store
                .list_sessions_for_cwd(&dir.path().display().to_string())
                .unwrap(),
            messages: Vec::new(),
            chat: ChatState::new(),
            tools: Vec::new(),
            plan: Some(plan),
            recovered: None,
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_ui_tx, ui_rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            config,
            dir.path().join("config.toml"),
            ctx,
            "ollama".to_string(),
            "qwen3.5:9b".to_string(),
            Some(store),
            bootstrap,
            tx,
            ui_rx,
        );
        app.open_tasks();
        match &app.overlay {
            Some(Overlay::Tasks(state)) => assert_eq!(state.tasks.len(), 2),
            _ => panic!("expected tasks overlay"),
        }
    }

    #[test]
    fn creates_and_switches_sessions() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        let first = app.current_session.clone();
        app.chat.push_user("hello session");
        app.record_prompt("hello session");
        assert_eq!(app.session_meta[0].title, "hello session");

        app.new_session();
        assert_ne!(app.current_session, first);
        assert_eq!(app.session_meta.len(), 2);
        match rx.try_recv() {
            Ok(AgentCommand::NewSession(id)) => assert_eq!(id, app.current_session),
            _ => panic!("expected NewSession"),
        }
        assert!(
            matches!(app.chat.items.last(), Some(ChatItem::Info(text)) if text.contains("New session"))
        );

        app.switch_session(first.clone());
        match rx.try_recv() {
            Ok(AgentCommand::SwitchSession(id)) => assert_eq!(id, first),
            _ => panic!("expected SwitchSession"),
        }
        assert_eq!(app.current_session, first);
        assert!(app.chat.items.iter().any(|item| matches!(
            item,
            ChatItem::User(text) if text == "hello session"
        )));
    }

    #[test]
    fn writes_handoff_on_shutdown() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.record_prompt("build the feature");
        app.chat.push_user("build the feature");
        app.chat
            .items
            .push(ChatItem::Assistant("implemented it".to_string()));
        app.shutdown();

        let handoff = std::fs::read_to_string(dir.path().join("HANDOFF.md")).unwrap();
        assert!(handoff.contains("# palicode handoff"));
        assert!(handoff.contains("build the feature"));
        assert!(handoff.contains("implemented it"));
        assert!(handoff.contains(&format!("palicode resume {}", app.current_session)));
    }

    #[test]
    fn mouse_click_focuses_panes() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();

        let sessions = app.layout.sessions;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sessions.x + 2,
            row: sessions.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.focus, Focus::Sessions);

        let agents = app.layout.agents;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: agents.x + 2,
            row: agents.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.focus, Focus::Agents);

        let input = app.layout.input;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: input.x + 2,
            row: input.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.focus, Focus::Chat);
        assert!(app.chat_insert);
    }

    #[test]
    fn typing_and_enter_submits_a_prompt() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        for ch in "hello".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match rx.try_recv() {
            Ok(AgentCommand::Submit(prompt)) => assert_eq!(prompt, "hello"),
            _ => panic!("expected Submit command"),
        }
        assert!(app.busy);
        assert!(!app.chat.items.is_empty());
    }

    #[test]
    fn bang_command_runs_local_shell() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        for ch in "!echo hi".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match rx.try_recv() {
            Ok(AgentCommand::LocalShell(command)) => assert_eq!(command, "echo hi"),
            _ => panic!("expected LocalShell command"),
        }
    }

    #[test]
    fn ctrl_r_recalls_prompt_history() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.record_prompt("first prompt");
        app.record_prompt("second prompt");
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "second prompt");
    }

    #[test]
    fn multiline_input_and_mention_index_are_available() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("src.rs"), "fn main() {}").unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.input.set("line one\nline two");
        assert_eq!(app.input.lines().len(), 2);
        assert!(app.mention_files.iter().any(|file| file == "src.rs"));
        assert!(
            filter_mentions(&app.mention_files, "src")
                .iter()
                .any(|file| file == "src.rs")
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
    }

    #[test]
    fn slash_plan_opens_plan_mode() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        for ch in "/plan create x".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.plan.pending);
        match rx.try_recv() {
            Ok(AgentCommand::GeneratePlan(task)) => assert_eq!(task, "create x"),
            _ => panic!("expected GeneratePlan command"),
        }
    }

    #[test]
    fn typing_slash_opens_filtered_command_picker() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Commands(_))));
        for ch in "pl".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let Some(Overlay::Commands(state)) = &app.overlay else {
            panic!("expected command picker");
        };
        assert!(
            state
                .entries
                .iter()
                .any(|entry| entry.insert.starts_with("/plan"))
        );
        assert!(
            state
                .entries
                .iter()
                .all(|entry| entry.insert.contains("pl"))
        );
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(app.input.value().starts_with("/plan "));
    }

    #[test]
    fn input_height_grows_for_wrapped_prompt_text() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let short = app.input_height(40);
        app.input.set("x".repeat(200));
        let long = app.input_height(40);
        assert!(long > short, "short={short} long={long}");
        assert!(long <= 14);
        let (lines, cursor_line, cursor_col) = app.input_layout(20);
        assert_eq!(lines.len(), 10);
        assert_eq!(cursor_line, 9);
        assert_eq!(cursor_col, 19);
    }

    #[test]
    fn slash_custom_command_sends_run_custom() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/commands")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/commands/deploy.md"),
            "---\ndescription: Deploy\n---\nDeploy $ARGUMENTS",
        )
        .unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        for ch in "/deploy staging".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match rx.try_recv() {
            Ok(AgentCommand::RunCustom { name, arguments }) => {
                assert_eq!(name, "deploy");
                assert_eq!(arguments, "staging");
            }
            _ => panic!("expected RunCustom command"),
        }
    }

    #[test]
    fn marquee_scrolls_long_titles() {
        let text = "a very long session title that does not fit";
        let first = marquee_text(text, 0, 10);
        let second = marquee_text(text, 1, 10);
        assert_eq!(first.chars().count(), 10);
        assert_eq!(second.chars().count(), 10);
        assert_ne!(first, second);
        assert_eq!(marquee_text("short", 5, 20), "short");
    }

    #[test]
    fn plus_button_creates_a_session() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let button = app.layout.new_session;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: button.x,
            row: button.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.session_meta.len(), 2);
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::NewSession(_))));
    }

    #[test]
    fn hovering_a_session_starts_marquee() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.session_meta[0].title = "a very long future session title for marquee".to_string();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let sessions = app.layout.sessions;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: sessions.x + 1,
            row: sessions.y + 4,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.hovered_session, Some(0));
    }

    #[test]
    fn diff_moves_to_the_main_panel() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one\nTWO\n").unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.on_agent_event(AgentEvent::Diff {
            tool: "edit_file".to_string(),
            diff: "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n".to_string(),
        });
        assert_eq!(app.main_view, MainView::Diff);
        assert_eq!(app.focus, Focus::Diff);

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.focus_pane(Focus::Chat, false);
        assert_eq!(app.main_view, MainView::Chat);
        terminal.draw(|frame| app.draw(frame)).unwrap();
    }

    #[test]
    fn diff_reject_key_reverts_file_and_renders() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one\nTWO\n").unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.on_agent_event(AgentEvent::Diff {
            tool: "edit_file".to_string(),
            diff: "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n".to_string(),
        });
        app.focus_pane(Focus::Diff, false);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        assert_eq!(
            app.diff.files[0].status,
            crate::ui::diff::FileStatus::Rejected
        );
        app.diff.toggle_mode();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(app.diff.mode, crate::ui::diff::DiffMode::Split);
    }

    #[test]
    fn fuzzy_matches_subsequences() {
        assert!(fuzzy_score("plan a task", "pat").is_some());
        assert!(fuzzy_score("plan a task", "zzz").is_none());
        assert_eq!(fuzzy_score("anything", ""), Some(0));
    }

    #[test]
    fn formats_token_counts() {
        assert_eq!(format_tokens(12), "12");
        assert_eq!(format_tokens(1_500), "1.5k");
        assert_eq!(format_tokens(2_000_000), "2.0M");
    }
}
